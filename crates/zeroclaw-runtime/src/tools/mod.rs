//! Tool subsystem for agent-callable capabilities.

pub mod attribution;
pub(crate) mod caller_ceiling;
#[cfg(any(
    feature = "tool-claude-code",
    feature = "tool-codex-cli",
    feature = "tool-opencode-cli"
))]
pub(crate) mod coding_cli_executor;
pub mod cron_add;
pub(crate) mod cron_common;
pub mod cron_list;
pub mod cron_remove;
pub mod cron_run;
pub mod cron_runs;
pub mod cron_update;
pub mod delegate;
mod delegate_progress;
pub mod deliver_file;
pub mod file_read;
pub mod model_switch;
pub mod param_options;
#[cfg(feature = "plugins-wasm")]
pub(crate) mod plugin_wake;
pub mod read_skill;
mod runtime_command_error;
pub mod schedule;
pub mod scoped;
pub mod security_ops;
pub mod send_message_to_peer;
pub mod shell;
pub(crate) mod shell_env;
pub(crate) mod shell_output;
pub mod skill_http;
pub mod skill_manage;
pub mod skill_tool;
pub mod sop_advance;
pub mod sop_approve;
pub mod sop_execute;
pub mod sop_list;
pub mod sop_status;
pub mod sop_workshop;
pub mod spawn_subagent;
pub mod todo_write;
pub(crate) mod undeclared_arguments;
pub mod verifiable_intent;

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
    build_deferred_tools_section_excluding, build_deferred_tools_section_filtered,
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
#[cfg(feature = "tool-project-intel")]
pub use zeroclaw_tools::report_template_tool::ReportTemplateTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::screenshot::ScreenshotTool;
pub use zeroclaw_tools::send_via::{
    AgentPeerGroupResolver, SendViaTool, TURN_ROUTING, TurnRoutingHandle,
};
pub use zeroclaw_tools::sessions::{
    AcpSessionReadView, SessionDeleteTool, SessionResetTool, SessionsCurrentTool,
    SessionsHistoryTool, SessionsListTool, SessionsSendTool,
};
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::text_browser::TextBrowserTool;
pub use zeroclaw_tools::tool_search::ToolSearchTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::weather_tool::WeatherTool;
pub use zeroclaw_tools::web_fetch::WebFetchTool;
#[cfg(feature = "tools-external")]
pub use zeroclaw_tools::web_search_tool::WebSearchTool;
pub use zeroclaw_tools::wrappers::{PathGuardedTool, RateLimitedTool};

use crate::live_config_authority::AgentExecutionCapability;

// Traits from zeroclaw-api
pub use zeroclaw_api::schema::{CleaningStrategy, SchemaCleanr};
pub use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, ToolSpec};

// Local tool re-exports (tools with root deps, kept in misc)
pub use cron_add::CronAddTool;
pub use cron_list::CronListTool;
pub use cron_remove::CronRemoveTool;
pub use cron_run::CronRunTool;
pub use cron_runs::CronRunsTool;
pub use cron_update::CronUpdateTool;
pub use delegate::DelegateTool;
pub use deliver_file::{
    DeliverFileTool, MAX_DELIVER_FILE_BYTES, attachment_deliver_uri,
    read_delivered_artifact_bounded,
};
pub use file_read::FileReadTool;
pub use model_switch::ModelSwitchTool;
pub use read_skill::ReadSkillTool;
pub use schedule::ScheduleTool;
pub use security_ops::SecurityOpsTool;
pub use send_message_to_peer::SendMessageToPeerTool;
pub use shell::ShellTool;
pub use skill_http::SkillHttpTool;
pub use skill_tool::{SkillBuiltinTool, SkillShellTool};
pub use sop_advance::SopAdvanceTool;
pub use sop_approve::SopApproveTool;
pub use sop_execute::SopExecuteTool;
pub use sop_list::SopListTool;
pub use sop_status::SopStatusTool;
pub use sop_workshop::SopWorkshopTool;
pub use spawn_subagent::SpawnSubagentTool;
pub use todo_write::TodoWriteTool;
pub use verifiable_intent::VerifiableIntentTool;

/// Re-entrant agent-spawning tools that must never be collapsed by the
/// per-turn duplicate-call guard: launching several with the same prompt
/// (redundancy, sampling, fan-out) is intentional, not an accidental
/// repeat. Unioned with config-provided exemptions in the tool-call loop.
pub const REENTRANT_AGENT_TOOLS: &[&str] = &[SpawnSubagentTool::NAME, DelegateTool::NAME];

use crate::platform::{NativeRuntime, RuntimeAdapter};
use crate::security::{Sandbox, SecurityPolicy, create_sandbox};
use crate::sop::audit::SopAuditLogger;
use crate::sop::engine::SopEngine;
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use zeroclaw_api::memory_traits::{
    ExportFilter, MemoryCategory, MemoryEntry, MemoryStats, PrincipalScope, ProceduralMessage,
    StoreOptions,
};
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

/// Thin wrapper that makes an `Arc<dyn Tool>` usable as `Box<dyn Tool>`.
pub struct ArcToolRef(pub Arc<dyn Tool>);
// ArcToolRef is the public constructor name for ArcToolWrapper

#[async_trait]
impl Tool for ArcToolRef {
    fn requires_unrestricted_principal(&self) -> bool {
        self.0.requires_unrestricted_principal()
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

/// Serply credential override state for `WebSearchTool`.
///
/// `Some(_)` when the config loader applied `ZEROCLAW_web_search__serply_api_key`
/// (the inner value is the in-memory credential, `None` for a blank override),
/// so the schema-mirror value wins for this process. `None` when no override is
/// active, in which case the tool keeps resolving `[web_search] serply_api_key`
/// from `config.toml` at use time so rotation and removal take effect without a
/// restart.
#[cfg(feature = "tools-external")]
fn serply_api_key_override(root_config: &Config) -> Option<Option<String>> {
    root_config
        .prop_is_env_overridden("web_search.serply_api_key")
        .then(|| root_config.web_search.serply_api_key.clone())
}

fn any_coding_cli_tool_enabled(root_config: &Config) -> bool {
    (cfg!(feature = "tool-claude-code") && root_config.claude_code.enabled)
        || (cfg!(feature = "tool-codex-cli") && root_config.codex_cli.enabled)
        || (cfg!(feature = "tool-opencode-cli") && root_config.opencode_cli.enabled)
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
}

impl ArcDelegatingTool {
    fn boxed(inner: Arc<dyn Tool>) -> Box<dyn Tool> {
        Box::new(Self { inner })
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
        self.inner.execute(args).await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &zeroclaw_api::tool::ToolExecutionContext,
    ) -> anyhow::Result<ToolResult> {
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
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("constructor-enter", name, 0, 0);
        registry.push(constructor());
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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

/// Builds the plain (non-sandbox-aware) shell tool `default_tools_with_runtime`
/// registers, as a concrete `ShellTool` rather than a boxed `dyn Tool`. Kept as
/// its own function so tests can inspect fields (`sandbox_name()`,
/// `timeout_secs()`) a `Box<dyn Tool>` would otherwise erase, with zero risk
/// of drifting from what production actually constructs — this function IS
/// the construction production uses, not a hand-rebuilt mirror of it.
pub(crate) fn build_default_shell_tool(
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
) -> ShellTool {
    let persistent_writes = runtime.has_filesystem_access();
    ShellTool::new(security, runtime).with_persistent_writes(persistent_writes)
}

/// Assembles a shell tool from an already-resolved `sandbox`, applying the
/// same `shell_timeout_secs == 0 -> inherit the global default` contract
/// production uses. Single source of truth for that assembly, reused by both
/// `runtime_shell_assembly` (the seam [`all_tools_with_runtime`] and
/// [`shell_tool_for_runtime`] build through, which resolves `sandbox` from the
/// caller's own `RiskProfileConfig`) and `delegate.rs`'s `Bounded` cross-profile
/// target reconstruction (which resolves it from the target's
/// `SecurityPolicy` via [`SecurityPolicy::sandbox_config`], since a Bounded
/// delegate only has a `SecurityPolicy`, not the `RiskProfileConfig` it came
/// from) — so the two paths cannot silently diverge on this assembly step
/// again. Sandbox *resolution* deliberately stays at each call site rather
/// than moving into this function, since the two callers resolve it from
/// different source types and `all_tools_with_runtime` already needs the
/// resolved `Arc<dyn Sandbox>` for its `coding_cli_executor` too — resolving
/// it again in here would mean two independent `create_sandbox` calls inside
/// the same registry build, not one.
pub(crate) fn build_sandboxed_shell_tool(
    security: Arc<SecurityPolicy>,
    runtime: Arc<dyn RuntimeAdapter>,
    sandbox: Arc<dyn crate::security::Sandbox>,
    global_shell_timeout_secs: u64,
) -> ShellTool {
    let persistent_writes = runtime.has_filesystem_access();
    let timeout_secs = if security.shell_timeout_secs > 0 {
        security.shell_timeout_secs
    } else {
        global_shell_timeout_secs
    };
    ShellTool::new_with_sandbox(security, runtime, sandbox)
        .with_timeout_secs(timeout_secs)
        .with_persistent_writes(persistent_writes)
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
            build_default_shell_tool(security.clone(), runtime),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileReadTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(DeliverFileTool::new(security.clone()), security.clone()),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileWriteTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileEditTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
            ),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(GlobSearchTool::new(security.clone()), security.clone()),
            security.clone(),
        )),
        Box::new(RateLimitedTool::new(
            PathGuardedTool::new(ContentSearchTool::new(security.clone()), security.clone()),
            security,
        )),
    ];
    if !has_shell_access {
        tools.retain(|tool| tool.name() != "shell");
    }
    tools
}

/// Tool names whose construction bakes in a `SecurityPolicy`
/// (`workspace_dir`/`allowed_roots`/`forbidden_paths`): the set built by
/// [`default_tools_with_runtime`] plus [`image_info_tool`]. A `Bounded` delegate to a
/// target whose risk profile differs from the caller's must rebuild exactly these
/// against the target's own policy rather than reuse the caller's already-built
/// instances — see `delegate.rs`'s `Bounded` branch. Kept in sync with the
/// constructors by `filesystem_tool_names_match_constructed_tools` below.
pub const FILESYSTEM_TOOL_NAMES: &[&str] = &[
    "shell",
    "file_read",
    "file_write",
    "file_edit",
    "glob_search",
    "content_search",
    "deliver_file",
    "image_info",
];

/// Tool names that bind `workspace_dir`/`SecurityPolicy` state at construction
/// time the exact same way as `FILESYSTEM_TOOL_NAMES`, but are only built by
/// [`all_tools_with_runtime`] (config-gated, several disabled by default) —
/// not by the smaller [`default_tools_with_runtime`]. A `Bounded` delegate to
/// a cross-profile target must rebuild these against the target's own policy
/// too, and `delegate.rs`'s `Bounded` branch does (`target_workspace_bound_tools`).
/// A name that was not rebuilt is never reused unless `SAFE_FOR_BOUNDED_REUSE`
/// lists it. See each
/// constructor function above for the exact captured field: `git_operations`,
/// `backup`, `data_management` (these two work on the shared data directory,
/// but capture the agent's `SecurityPolicy` that confines them;
/// `data_management`'s `purge` command deletes files), `linkedin`, `image_gen`, `pushover` (reads credentials from
/// `workspace_dir/.env`), `screenshot`, `file_upload`, `file_upload_bundle`,
/// `file_download` (all capture `workspace_dir`/`SecurityPolicy` directly),
/// `browser` (resolves screenshot destinations through the captured
/// `SecurityPolicy` with the same guards as `file_write`/`file_edit`), and the
/// coding-CLI tools (each bound to `security` and a `coding_cli_executor`
/// built from the caller's own `sandbox`). Kept in sync with the constructors
/// by `workspace_bound_tool_names_beyond_default_are_actually_constructed`
/// below.
pub const WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT: &[&str] = &[
    "git_operations",
    "backup",
    "data_management",
    "linkedin",
    "image_gen",
    "pushover",
    "screenshot",
    "file_upload",
    "file_upload_bundle",
    "file_download",
    "browser",
    "claude_code",
    "claude_code_runner",
    "codex_cli",
    "opencode_cli",
];

/// Tool names that bind the CALLER's `agent_alias` (and sometimes `security`)
/// at construction time - a distinct capture mechanism from
/// `FILESYSTEM_TOOL_NAMES`/`WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT`
/// (`workspace_dir`/`SecurityPolicy`), but the exact same underlying bug: a
/// `Bounded` delegate to a cross-profile target that was handed the
/// caller's `ToolArcRef`-wrapped instance would act using the CALLER's
/// identity, not the target's. Severity varies by tool - `spawn_subagent` is the most
/// severe (a target can synchronously spawn a SubAgent inheriting the
/// caller's full identity, `SecurityPolicy`, and permissions envelope);
/// `cron_add`/`cron_update`/`schedule` let a target create or modify
/// persistent scheduled jobs that later run - asynchronously, after the
/// delegate call ends - under the CALLER's risk profile (the scheduler
/// re-derives `SecurityPolicy::for_agent` from the job's stored
/// `agent_alias`, see `cron/scheduler.rs`); `cron_remove` lets a target
/// delete the caller's jobs; `send_message_to_peer` lets a target reach the
/// caller's peer set/channels; `read_skill` leaks the caller's workspace
/// skill files (same class of leak as the original bug, different
/// mechanism). Kept in sync with the constructors by
/// `identity_bound_tool_names_are_actually_constructed` below.
///
/// Capture is not always a field. `send_via` binds the caller's alias inside
/// a peer-group resolver closure, which is why grepping for an `agent_alias`
/// field misses it; `llm_task` bakes the caller's provider api_key.
///
/// `sop_approve` is in this list but cannot be rebuilt: the target may simply
/// not be in a checkpoint's `required_group`, so there is no correct instance
/// to hand it. It gets a refusing stub with the real schema instead
/// (`BoundedSopApproveDenied`). Note that this is authorization, not just
/// audit attribution: `authorize_checkpoint` resolves the approving principal
/// from this alias and returns `NotAuthorized` when it is outside the
/// required group, before it ever looks at the decision.
pub const IDENTITY_BOUND_TOOL_NAMES: &[&str] = &[
    "read_skill",
    "cron_add",
    "cron_update",
    "cron_remove",
    "cron_list",
    "cron_run",
    "cron_runs",
    "schedule",
    "send_message_to_peer",
    "spawn_subagent",
    "send_via",
    "llm_task",
    "sop_approve",
];

/// Tools a `Bounded` delegate target may reuse from the caller's registry
/// **as-is**, because they provably capture nothing that would differ if the
/// instance were built with the target's context.
///
/// This is the positive side of the inverted rule: the bounded fallback in
/// `DelegateTool` reuses a caller instance ONLY for a name listed here (or an
/// MCP tool the target's own bundles grant). Everything else that is not
/// rebuilt against the target's policy is OMITTED from the target registry.
/// A name added to the codebase and forgotten here loses functionality, it
/// does not silently inherit the caller's context - which is the property
/// the three hand-maintained inventories above cannot offer on their own.
///
/// Admission test, applied per tool by reading its constructor and its real
/// construction site in `all_tools_with_runtime`: *would any argument change
/// if this tool were built with the TARGET's context?* Every member below
/// answers no - none captures a `SecurityPolicy`, an agent alias, or a live
/// channel handle; their arguments come from `root_config`, from
/// process-wide shared handles, or from nothing at all.
///
/// `sop_workshop` is NOT a member either: its `PathBuf` is
/// `root_config.install_root_dir()`, the global install root, not the caller's
/// workspace, but `apply` writes a SOP definition there and reloads the shared
/// engine, so what it leaves behind outlives the turn. It is rebound to the
/// sealed ceiling (see [`REBOUND_BY_DOWNCAST_TOOL_NAMES`]) and refuses every
/// action except `list` and `inspect` while one is in force.
///
/// `sop_execute` and `sop_advance` are NOT members, although they hold no
/// `SecurityPolicy` either: `sop_execute` carries its initiating agent
/// (`.with_initiator(agent_alias)`), which lets a parked run resume as that
/// agent with its full policy and no ceiling, and both tools queue runs that
/// outlive the turn. They are listed in [`REBOUND_BY_DOWNCAST_TOOL_NAMES`]
/// instead, so a bounded target only ever receives an instance rebound to the
/// sealed ceiling.
pub const SAFE_FOR_BOUNDED_REUSE: &[&str] = &[
    // Unit structs: no fields at all.
    "calculator",
    "weather",
    "report_template",
    "TodoWrite",
    // `CloudPatternsTool::new()` takes no arguments: static pattern data.
    "cloud_patterns",
    // `(default_language, risk_sensitivity)`, both from `root_config.project_intel`.
    "project_intel",
    // Holds `Arc<KnowledgeGraph>` opened from `root_config.knowledge.db_path`.
    "knowledge",
    // Holds `root_config.cloud_ops` - domain config, not a `SecurityPolicy`.
    "cloud_ops",
    // Holds `root_config.security_ops` + its playbooks: "security" here is the
    // tool's problem domain (IaC scanning), not the caller's policy.
    "security_ops",
    // NOT stateless: `CanvasStore` wraps `Arc<RwLock<HashMap<..>>>`. It is
    // shared session state, and sharing it with a bounded target is the
    // intended behaviour - a bounded child works inside the caller's turn.
    "canvas",
    // The SOP tools below hold the shared `sop_engine`/`sop_audit`/metrics
    // handles that `all_tools_with_runtime` receives as parameters: the same
    // objects for caller and target. `sop_approve` is deliberately absent -
    // it is the one SOP tool built `.with_agent_alias(agent_alias)` - and so
    // are `sop_execute`/`sop_advance`, which are rebound to the ceiling
    // (`REBOUND_BY_DOWNCAST_TOOL_NAMES`) rather than reused. `sop_workshop`
    // is absent for the same reason.
    "sop_list",
    "sop_status",
    // Hold only the session backend, built from `config.data_dir` and the
    // global session-backend setting. `sessions_history`/`sessions_send` are
    // deliberately absent: those two do capture `security`.
    "sessions_current",
    "sessions_list",
    // Reads the shared, global `discord` archive DB, not per-agent memory.
    "discord_search",
    // Hold the global e-mail account map and auth service.
    "email_search",
    "email_read",
];

/// Tools a `Bounded` delegate target receives ONLY as an instance rebound to
/// the sealed caller ceiling (`rebound_with_ceiling`), found by downcasting the
/// caller's instance through [`Tool::as_any`].
///
/// This is the fail-closed counterpart to `SAFE_FOR_BOUNDED_REUSE`: when the
/// downcast does not resolve (the instance was wrapped, or `as_any` was not
/// forwarded), the name is OMITTED from the target registry. It is never
/// reused as-is, and that holds whether or not `root_config` is set - the
/// reuse list's own `deny_unclassified_reuse` switch does not apply to these
/// names. Reusing the caller's instance would hand the target a SOP tool whose
/// parked runs resume outside the ceiling.
pub const REBOUND_BY_DOWNCAST_TOOL_NAMES: &[&str] = &["sop_execute", "sop_advance", "sop_workshop"];

/// Test-only counterpart to `SAFE_FOR_BOUNDED_REUSE`, consulted only through
/// `is_test_only_safe_for_bounded_reuse` below so it never reaches a release
/// binary. These are mock fixtures from `zeroclaw-runtime`'s own
/// `#[cfg(test)] mod tests` - test-owned `Tool` impls that mutate a
/// test-local `Arc<AtomicBool>`/`CostTracker` to simulate a mid-run config
/// change, or that hold a gate open so a test can observe a tool while it is
/// running (`gate_tool`), or that panic inside `execute` so a test can observe
/// how a background worker recovers (`panic_tool`), never real tools a
/// production registry could construct. They cannot be classified by any of the real categories
/// (identity/workspace/channel/SOP-rebind) because they carry no such state to
/// rebind - reusing the caller's instance verbatim is what the test needs to
/// observe.
#[cfg(test)]
const TEST_ONLY_SAFE_FOR_BOUNDED_REUSE: &[&str] = &[
    "config_lowering_tool",
    "config_mode_flip_tool",
    "live_config_flip_tool",
    "gate_tool",
    "panic_tool",
];

/// `true` iff `name` is one of `TEST_ONLY_SAFE_FOR_BOUNDED_REUSE`, compiled
/// out entirely (always `false`, zero-cost) outside `cargo test` - the
/// `#[cfg(test)]` list above does not exist in that build, so the call site
/// in `delegate.rs` goes through this pair of functions rather than naming
/// the list directly, which would fail to compile for a release binary.
#[cfg(test)]
pub(crate) fn is_test_only_safe_for_bounded_reuse(name: &str) -> bool {
    TEST_ONLY_SAFE_FOR_BOUNDED_REUSE.contains(&name)
}

#[cfg(not(test))]
pub(crate) fn is_test_only_safe_for_bounded_reuse(_name: &str) -> bool {
    false
}

/// The vision `image_info` tool, wrapped exactly like every other filesystem-boundary
/// tool (`RateLimitedTool` + `PathGuardedTool`). Factored out of the big assembly
/// function below so a `Bounded` delegate target can rebuild it against its own
/// `SecurityPolicy` without duplicating the wrapper stack (see
/// [`FILESYSTEM_TOOL_NAMES`]).
pub fn image_info_tool(security: Arc<SecurityPolicy>) -> Box<dyn Tool> {
    Box::new(RateLimitedTool::new(
        PathGuardedTool::new(ImageInfoTool::new(security.clone()), security.clone()),
        security,
    ))
}

// ── Factories for WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT ─────────────────
//
// Each function below rebuilds exactly one of the tools from
// `WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT`, gated the same way
// `all_tools_with_runtime` gates it. Factored out (same principle as
// `image_info_tool`/`build_sandboxed_shell_tool` above) so a `Bounded`
// delegate's target reconstruction (`delegate.rs`) calls the SAME
// construction code `all_tools_with_runtime` does, instead of a hand-rebuilt
// copy that could silently drift from it.

/// Rebuilds `git_operations` bound to `security.workspace_dir` - unconditional
/// in production (`all_tools_with_runtime` never gates it), so this always
/// returns a tool. Takes the SAME `RuntimeGitCommandBoundary` the main
/// registry's own inline construction uses (sandbox + runtime kind), not
/// `GitOperationsTool::new`'s plain constructor - that one installs
/// `UnconfiguredGitCommandBoundary`, which fails every write-classified
/// operation closed unconditionally. This helper's one caller
/// (`delegate.rs`'s `rebuild_target_git_operations_tool`) supplies the
/// TARGET's own sandbox/runtime kind, the same way
/// `rebuild_target_shell_tool` already does for `shell`.
pub(crate) fn git_operations_tool(
    security: Arc<SecurityPolicy>,
    runtime_kind: zeroclaw_config::schema::RuntimeKind,
    sandbox: Arc<dyn Sandbox>,
) -> Arc<dyn Tool> {
    Arc::new(GitOperationsTool::new_with_command_boundary(
        security,
        Arc::new(RuntimeGitCommandBoundary {
            sandbox,
            runtime_kind,
        }),
    ))
}

/// Rebuilds `backup` for the shared data root under the supplied agent policy,
/// gated like `all_tools_with_runtime` (`root_config.backup.enabled`).
pub(crate) fn backup_tool(
    data_root: &std::path::Path,
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.backup.enabled {
        return None;
    }
    Some(Arc::new(BackupTool::new_with_data_root_and_security(
        data_root.to_path_buf(),
        root_config.backup.include_dirs.clone(),
        root_config.backup.max_keep,
        security,
    )))
}

/// Rebuilds `data_management` for the shared data root under the supplied
/// agent policy, gated like `all_tools_with_runtime` (`data_retention.enabled`).
pub(crate) fn data_management_tool(
    data_root: &std::path::Path,
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.data_retention.enabled {
        return None;
    }
    Some(Arc::new(
        DataManagementTool::new_with_data_root_and_security(
            data_root.to_path_buf(),
            root_config.data_retention.retention_days,
            security,
        ),
    ))
}

/// Rebuilds `linkedin` bound to the given `workspace_dir`, gated like
/// `all_tools_with_runtime` gates it (`root_config.linkedin.enabled`). `None`
/// when disabled. See [`git_operations_tool`] for why `workspace_dir` is a
/// separate parameter rather than read from `security.workspace_dir`.
#[cfg(feature = "tool-linkedin")]
pub(crate) fn linkedin_tool(
    security: Arc<SecurityPolicy>,
    workspace_dir: &std::path::Path,
    root_config: &zeroclaw_config::schema::Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.linkedin.enabled {
        return None;
    }
    Some(Arc::new(LinkedInTool::new(
        security,
        workspace_dir.to_path_buf(),
        root_config.linkedin.api_version.clone(),
        root_config.linkedin.content.clone(),
        root_config.linkedin.image.clone(),
    )))
}

/// Rebuilds `image_gen` bound to the given `workspace_dir`, gated like
/// `all_tools_with_runtime` gates it (`root_config.image_gen.enabled`). `None`
/// when disabled OR when construction fails (logged, mirroring the
/// production registration path). See [`git_operations_tool`] for why
/// `workspace_dir` is a separate parameter rather than read from
/// `security.workspace_dir`.
#[cfg(feature = "tools-external")]
pub(crate) fn image_gen_tool(
    security: Arc<SecurityPolicy>,
    workspace_dir: &std::path::Path,
    root_config: &zeroclaw_config::schema::Config,
    persistent_writes: bool,
) -> Option<Arc<dyn Tool>> {
    if !root_config.image_gen.enabled {
        return None;
    }
    match ImageGenTool::new_with_persistence(
        security,
        workspace_dir.to_path_buf(),
        root_config.image_gen.default_model.clone(),
        root_config.image_gen.api_key_env.clone(),
        persistent_writes,
        root_config.security.nat64_prefixes.clone(),
    ) {
        Ok(tool) => Some(Arc::new(tool)),
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "image_gen: failed to construct tool for a Bounded delegate target, skipping"
            );
            None
        }
    }
}

/// Rebuilds `pushover` bound to the given `workspace_dir` - unconditional in
/// production (`all_tools_with_runtime` never gates it), so this always
/// returns a tool. `PushoverTool` reads `PUSHOVER_TOKEN`/`PUSHOVER_USER_KEY`
/// from `workspace_dir/.env`, so a `Bounded` cross-profile target must get its
/// own workspace here, not the caller's.
#[cfg(feature = "tools-external")]
pub(crate) fn pushover_tool(
    security: Arc<SecurityPolicy>,
    workspace_dir: &std::path::Path,
) -> Arc<dyn Tool> {
    Arc::new(PushoverTool::new(security, workspace_dir.to_path_buf()))
}

/// Rebuilds `screenshot` bound to `security` - unconditional in production
/// (`all_tools_with_runtime` never gates it). `ScreenshotTool` writes its
/// output under `security.workspace_dir`, so a `Bounded` cross-profile target
/// must get a `security` bound to its own workspace here, not the caller's.
#[cfg(feature = "tools-external")]
pub(crate) fn screenshot_tool(security: Arc<SecurityPolicy>) -> Arc<dyn Tool> {
    Arc::new(ScreenshotTool::new(security))
}

/// Rebuilds `file_upload` bound to `security`, gated like
/// `all_tools_with_runtime` gates it (`root_config.file_upload.url` set and
/// non-blank). `None` when disabled. `FileUploadTool` resolves its source
/// file path through the captured `SecurityPolicy`, so a `Bounded`
/// cross-profile target must get its own policy here, not the caller's.
pub(crate) fn file_upload_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
) -> Option<Arc<dyn Tool>> {
    if root_config
        .file_upload
        .url
        .as_deref()
        .is_none_or(|u| u.trim().is_empty())
    {
        return None;
    }
    Some(Arc::new(FileUploadTool::new(
        security,
        root_config.file_upload.clone(),
    )))
}

/// Rebuilds `file_upload_bundle` bound to `security`, gated like
/// `all_tools_with_runtime` gates it (`root_config.file_upload_bundle.url` set
/// and non-blank). `None` when disabled. See [`file_upload_tool`] for why
/// `security` must be the target's own policy.
pub(crate) fn file_upload_bundle_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
) -> Option<Arc<dyn Tool>> {
    if root_config
        .file_upload_bundle
        .url
        .as_deref()
        .is_none_or(|u| u.trim().is_empty())
    {
        return None;
    }
    Some(Arc::new(FileUploadBundleTool::new(
        security,
        root_config.file_upload_bundle.clone(),
    )))
}

/// Rebuilds `file_download` bound to `security`, gated like
/// `all_tools_with_runtime` gates it (`root_config.file_download.url` set and
/// non-blank). `None` when disabled. See [`file_upload_tool`] for why
/// `security` must be the target's own policy.
pub(crate) fn file_download_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
    persistent_writes: bool,
) -> Option<Arc<dyn Tool>> {
    if root_config
        .file_download
        .url
        .as_deref()
        .is_none_or(|u| u.trim().is_empty())
    {
        return None;
    }
    Some(Arc::new(FileDownloadTool::new_with_persistence(
        security,
        root_config.file_download.clone(),
        persistent_writes,
    )))
}

/// Rebuilds `browser` bound to `security`, gated like `all_tools_with_runtime`
/// gates it (`browser_config.enabled`). `None` when disabled OR when
/// construction fails (logged, mirroring the production registration path).
/// `BrowserTool` resolves screenshot destinations through the captured
/// `SecurityPolicy` with the same guards as `file_write`/`file_edit`
/// (`browser.rs`'s `validate_screenshot_target`), so a `Bounded`
/// cross-profile target must get its own policy here, not the caller's.
/// `browser_config` itself is not workspace-scoped (same config object for
/// caller and target), unlike `security`.
#[cfg(feature = "tools-external")]
pub(crate) fn browser_tool(
    security: Arc<SecurityPolicy>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
) -> Option<Arc<dyn Tool>> {
    // Full browser automation is gated on `automation_enabled` alone, a
    // SEPARATE and INDEPENDENT flag from `enabled` (`schema.rs`'s own
    // doc-comment on `BrowserConfig`, confirmed by its `integration_active()`
    // helper being `enabled || automation_enabled`, never an AND) — master's
    // addition: it drives a real Chrome/Chromium session that may already be
    // logged in, so `[browser] enabled` alone must not grant it. Checked
    // HERE, in the shared factory, not just at the top-level call site —
    // `delegate.rs:3872` calls this same factory for the `Bounded` rebuild,
    // and a gate added only at the unbounded call site would leave a bounded
    // target able to get full automation whenever `enabled` alone was set.
    if !browser_config.automation_enabled {
        return None;
    }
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
        Ok(tool) => Some(Arc::new(RateLimitedTool::new(tool, security))),
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "browser: failed to construct tool, skipping registration"
            );
            None
        }
    }
}

/// Tools a `Bounded` delegate target must never receive, even though the
/// deny-by-default fallback would already drop them.
///
/// The fallback denies anything unclassified, so listing them changes no
/// behaviour. It records a decision instead: without this list, each of these
/// is denied by the accident of nobody having classified it, and a later
/// commit could "restore" one to `SAFE_FOR_BOUNDED_REUSE` without ever
/// confronting why it was absent.
///
/// - `model_switch` switches the active model process-wide. The repo already
///   sets this precedent for ephemeral children: `all_tools_with_runtime`
///   strips it for a SubAgent caller, on the grounds that such a child "must
///   not be able to switch the active model out from under the parent". A
///   bounded delegate is the same case.
/// - `mcp_resources` and `mcp_prompts` each hold an `Arc<McpRegistry>` - the
///   CALLER's registry, listing the resources and prompts of the CALLER's MCP
///   servers. They are MCP-origin but carry no `<server>__` prefix, so the
///   per-server rule that admits real MCP tools cannot classify them: it
///   matches a target's granted servers by prefix, and these names have none.
///   Reusing them would hand a target the caller's MCP surface - the same
///   boundary bug, on a surface the tool inventory never enumerated because
///   they are built by `build_mcp_capability_tools`, outside
///   `all_tools_with_runtime`.
/// - The four `a2a_*` tools are built `A2aXTool::new(client, security.clone())`:
///   each captures the CALLER's `SecurityPolicy`. That fails the admission test
///   of `SAFE_FOR_BOUNDED_REUSE`, and no factory rebuilds them against a
///   target's policy. (The shared client resolves peers from the live config
///   handle, or from a snapshot of the root config the registry was built with
///   when none was passed; neither is specific to the caller's policy, so the
///   policy capture alone decides this.) They were left unclassified by the
///   maximal-registry fixture, which never enabled `[a2a.client]`; this records
///   the decision the fallback was already making for them.
pub const BOUNDED_DENIED_TOOL_NAMES: &[&str] = &[
    "model_switch",
    "mcp_resources",
    "mcp_prompts",
    "a2a_discover",
    "a2a_send",
    "a2a_get_task",
    "a2a_cancel",
];

/// Tools that capture BOTH the caller's `SecurityPolicy` and a live channel
/// handle at construction time.
///
/// They cannot be reused (the policy gate is inside each tool, not in the
/// `RateLimitedTool` wrapper, so re-wrapping a caller instance changes
/// nothing), and they cannot simply be rebuilt either: a fresh handle map
/// would be empty, giving the target a tool that looks available in the prompt
/// and then fails at runtime with no channel to answer on. So they are rebuilt
/// against `target_policy` while KEEPING the caller's live handle - the gate
/// becomes the target's, the delivery route stays connected.
///
/// A missing handle means the tool is omitted rather than reused: an empty map
/// is worse than an absent tool.
pub const CHANNEL_REBOUND_TOOL_NAMES: &[&str] = &[
    "ask_user",
    "poll",
    "reaction",
    "channel_room",
    "git_forge",
    "escalate_to_human",
];

/// The live channel handles a `DelegateTool` needs to rebuild the
/// [`CHANNEL_REBOUND_TOOL_NAMES`] tools (and `send_via`) for a `Bounded`
/// target without disconnecting them.
///
/// These are the same maps the caller's own tools hold, created once in
/// `all_tools_with_runtime` and bound to real channels later by the daemon.
/// Two of them are shared by design: `reaction` backs `git_forge` as well, and
/// `ask_user` backs `send_via`.
#[derive(Clone, Default)]
pub struct DelegateChannelHandles {
    pub poll: Option<PerToolChannelHandle>,
    pub reaction: Option<PerToolChannelHandle>,
    pub channel_room: Option<PerToolChannelHandle>,
    pub ask_user: Option<PerToolChannelHandle>,
    pub escalate: Option<PerToolChannelHandle>,
}

/// Rebuilds `ask_user` bound to `security`, keeping the caller's live channel
/// handle. `AskUserTool` gates on its captured policy internally, so a
/// `Bounded` cross-profile target reusing the caller's instance would prompt
/// under the CALLER's autonomy.
pub(crate) fn ask_user_tool(
    security: Arc<SecurityPolicy>,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    Arc::new(AskUserTool::new(security, handle))
}

/// Rebuilds `poll` bound to `security`, keeping the caller's live handle.
pub(crate) fn poll_tool(
    security: Arc<SecurityPolicy>,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    Arc::new(PollTool::new(security, handle))
}

/// Rebuilds `reaction` bound to `security`, keeping the caller's live handle.
pub(crate) fn reaction_tool(
    security: Arc<SecurityPolicy>,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    Arc::new(ReactionTool::new(security, handle))
}

/// Rebuilds `channel_room` bound to `security`, keeping the caller's live
/// handle.
pub(crate) fn channel_room_tool(
    security: Arc<SecurityPolicy>,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    Arc::new(ChannelRoomTool::new(security, handle))
}

/// Rebuilds `git_forge` bound to `security`. Shares the `reaction` handle in
/// production, and does so here too.
pub(crate) fn git_forge_tool(
    security: Arc<SecurityPolicy>,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    Arc::new(GitForgeTool::new(security, handle))
}

/// Rebuilds `escalate_to_human` bound to `security`, keeping the caller's live
/// handle. The alert-channel list is global (`root_config.escalation`), so it
/// is the same for caller and target.
pub(crate) fn escalate_to_human_tool(
    security: Arc<SecurityPolicy>,
    alert_channels: Vec<String>,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    Arc::new(EscalateToHumanTool::new(security, alert_channels, handle))
}

/// Rebuilds `send_via` bound to `security` and to `agent_alias`'s OWN peer
/// groups, keeping the caller's live handle.
///
/// The alias capture here is a closure, not a field: `SendViaTool` takes an
/// `AgentPeerGroupResolver` that filters peer groups by alias. Reused from the
/// caller, a `Bounded` target routes through the CALLER's peer groups - which
/// is why a grep for an `agent_alias` field misses this tool entirely.
///
/// `live_config` mirrors `all_tools_with_runtime`: a live handle so reloads
/// take effect, falling back to a snapshot when there is none.
pub(crate) fn send_via_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    agent_alias: &str,
    handle: PerToolChannelHandle,
) -> Arc<dyn Tool> {
    let agent_peer_groups: AgentPeerGroupResolver = if let Some(live) = live_config {
        let alias = agent_alias.to_string();
        Arc::new(move || filter_agent_peer_groups(&live.read(), &alias))
    } else {
        let snapshot = filter_agent_peer_groups(root_config, agent_alias);
        Arc::new(move || snapshot.clone())
    };
    Arc::new(SendViaTool::new(security, handle, agent_peer_groups))
}

/// Tools that bind the caller's `SecurityPolicy` for its autonomy/rate gate but
/// whose remaining constructor arguments are global (credentials and endpoint
/// config read from `root_config`, or process-wide shared handles).
///
/// Reusing a caller instance would gate a `Bounded` target's network and SaaS
/// calls against the CALLER's autonomy: a read-only target would act with the
/// caller's `can_act()`. Rebuilding them against `target_policy` restores the
/// capability under the target's own limits.
///
/// Verified per tool by reading the constructor AND its construction site in
/// `all_tools_with_runtime`: every non-`security` argument comes from
/// `root_config` (or from a parameter that all seven production callers of
/// `all_tools_with_runtime` supply from that same global config), so none of
/// them would differ if the tool were built for the target instead. The
/// per-agent resolution that does exist in this function - the model provider
/// api_key - feeds other tools, not these.
pub const AUTONOMY_REBOUND_TOOL_NAMES: &[&str] = &[
    "http_request",
    "web_fetch",
    "text_browser",
    "browser_open",
    "browser_delegate",
    "notion",
    "jira",
    "composio",
    "google_workspace",
    "microsoft365",
    "model_routing_config",
    "proxy_config",
    "sessions_history",
    "sessions_send",
    // Its inner tool takes only global config, but the INSTANCE registered for
    // it is `RateLimitedTool<WebSearchTool>`, and the wrapper meters against
    // the policy it was built with. Reusing the caller's would spend a
    // Bounded target's calls out of the caller's hourly budget - and refuse
    // them once the caller's is spent, whatever the target's own budget says.
    "web_search_tool",
];

/// Rebuilds `http_request` bound to `security`, gated and wrapped exactly as
/// `all_tools_with_runtime` does it (`http_config.enabled`, `RateLimitedTool`).
/// `None` when disabled or when construction fails (logged, mirroring the
/// production registration path).
/// Build the registered `web_search_tool` INSTANCE - the rate-limiting wrapper
/// included, not just the inner search tool.
///
/// The wrapper is where the policy lives: `WebSearchTool` itself has no
/// `security` field, so reasoning about the inner struct says the instance is
/// free of caller capture while the instance a registry actually holds meters
/// every call against whichever policy the wrapper was built with. Both the
/// production registry and the `Bounded` delegate rebuild go through here, so
/// the two cannot construct it differently.
#[cfg(feature = "tools-external")]
pub(crate) fn web_search_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.web_search.enabled {
        return None;
    }
    // Rate-limited like every other outbound-network tool (see web_fetch and
    // http_request): without the wrapper an agent loop could issue unbounded
    // searches against the configured provider, and against the default
    // scrape path, which gets the machine blocked.
    Some(Arc::new(RateLimitedTool::new(
        WebSearchTool::new_with_config_and_anysearch_override(
            root_config.web_search.search_provider.clone(),
            root_config.web_search.brave_api_key.clone(),
            root_config.web_search.tavily_api_key.clone(),
            root_config.web_search.jina_api_key.clone(),
            root_config
                .pre_override_snapshots
                .contains_key("web_search.anysearch_api_key")
                .then(|| root_config.web_search.anysearch_api_key.clone()),
            root_config.web_search.searxng_instance_url.clone(),
            root_config.web_search.max_results,
            root_config.web_search.timeout_secs,
            root_config.config_path.clone(),
            root_config.secrets.encrypt,
        )
        .with_serply_api_key_override(serply_api_key_override(root_config))
        // The loader applies `ZEROCLAW_web_search__keenable_api_key` in
        // memory only. Without handing it over, the tool would reread
        // `config.toml` and miss an env-only key, or send a stored key
        // that a blank override was meant to suppress.
        .with_keenable_api_key_override(WebSearchTool::keenable_api_key_override(root_config)),
        security,
    )))
}

pub(crate) fn http_request_tool(
    security: Arc<SecurityPolicy>,
    http_config: &zeroclaw_config::schema::HttpRequestConfig,
    root_config: &Config,
) -> Option<Arc<dyn Tool>> {
    if !http_config.enabled {
        return None;
    }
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
        Ok(tool) => Some(Arc::new(RateLimitedTool::new(tool, security))),
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "http_request: failed to construct tool, skipping registration"
            );
            None
        }
    }
}

/// Rebuilds `web_fetch` bound to `security`, gated and wrapped exactly as
/// `all_tools_with_runtime` does it (`web_fetch_config.enabled`,
/// `RateLimitedTool`).
pub(crate) fn web_fetch_tool(
    security: Arc<SecurityPolicy>,
    web_fetch_config: &zeroclaw_config::schema::WebFetchConfig,
    root_config: &Config,
) -> Option<Arc<dyn Tool>> {
    if !web_fetch_config.enabled {
        return None;
    }
    match WebFetchTool::new(
        security.clone(),
        web_fetch_config.allowed_domains.clone(),
        web_fetch_config.blocked_domains.clone(),
        web_fetch_config.max_response_size,
        web_fetch_config.timeout_secs,
        web_fetch_config.firecrawl.clone(),
        web_fetch_config.allowed_private_hosts.clone(),
        root_config.security.nat64_prefixes.clone(),
    ) {
        Ok(tool) => Some(Arc::new(RateLimitedTool::new(tool, security))),
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "web_fetch: failed to construct tool, skipping registration"
            );
            None
        }
    }
}

/// Rebuilds `text_browser` bound to `security`, gated as
/// `all_tools_with_runtime` gates it (`root_config.text_browser.enabled`).
#[cfg(feature = "tools-external")]
pub(crate) fn text_browser_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.text_browser.enabled {
        return None;
    }
    match TextBrowserTool::new_with_private_hosts(
        security,
        root_config.text_browser.preferred_browser.clone(),
        root_config.text_browser.timeout_secs,
        root_config.text_browser.allowed_private_hosts.clone(),
        root_config.security.nat64_prefixes.clone(),
    ) {
        Ok(tool) => Some(Arc::new(tool)),
        Err(e) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "text_browser: failed to construct tool, skipping registration"
            );
            None
        }
    }
}

/// Rebuilds `browser_open` bound to `security`, gated as
/// `all_tools_with_runtime` gates it (`browser_config.enabled`).
/// `browser_config` itself is not workspace-scoped (same config object for
/// caller and target), unlike `security` - the same split as [`browser_tool`].
#[cfg(feature = "tools-external")]
pub(crate) fn browser_open_tool(
    security: Arc<SecurityPolicy>,
    browser_config: &zeroclaw_config::schema::BrowserConfig,
) -> Option<Arc<dyn Tool>> {
    if !browser_config.enabled {
        return None;
    }
    match BrowserOpenTool::new_with_private_hosts(
        security,
        browser_config.allowed_domains.clone(),
        browser_config.allowed_private_hosts.clone(),
    ) {
        Ok(tool) => Some(Arc::new(tool)),
        Err(e) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "browser_open: failed to construct tool, skipping registration"
            );
            None
        }
    }
}

/// Rebuilds `browser_delegate` bound to `security`, gated as
/// `all_tools_with_runtime` gates it (config plus runtime shell access).
#[cfg(feature = "tools-external")]
pub(crate) fn browser_delegate_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
    has_shell_access: bool,
) -> Option<Arc<dyn Tool>> {
    if !root_config.browser_delegate.enabled {
        return None;
    }
    if !has_shell_access {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "browser_delegate: skipped registration because the current runtime does not allow shell access"
        );
        return None;
    }
    Some(Arc::new(BrowserDelegateTool::new(
        security,
        root_config.browser_delegate.clone(),
    )))
}

/// Rebuilds `notion` bound to `security`. The API key is global
/// (`root_config.notion.api_key`, or the `NOTION_API_KEY` env var), never
/// per-agent, so only the policy differs between caller and target.
#[cfg(feature = "tool-notion")]
pub(crate) fn notion_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.notion.enabled {
        return None;
    }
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
        return None;
    }
    Some(Arc::new(NotionTool::new(notion_api_key, security)))
}

/// Rebuilds `jira` bound to `security`. Base URL, credentials and allowed
/// actions are global (`root_config.jira`), never per-agent.
#[cfg(feature = "tool-jira")]
pub(crate) fn jira_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.jira.enabled {
        return None;
    }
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
        return None;
    }
    if root_config.jira.base_url.trim().is_empty() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "Jira tool enabled but jira.base_url is empty — skipping registration"
        );
        return None;
    }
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
    Some(Arc::new(JiraTool::new(
        root_config.jira.base_url.trim().to_string(),
        email,
        api_token,
        root_config.jira.allowed_actions.clone(),
        security,
        root_config.jira.timeout_secs,
    )))
}

/// Rebuilds `composio` bound to `security`. The key and entity id are the
/// global `root_config.composio` values every caller of
/// `all_tools_with_runtime` passes down, not per-agent credentials.
#[cfg(feature = "tool-composio")]
pub(crate) fn composio_tool(
    security: Arc<SecurityPolicy>,
    composio_key: Option<&str>,
    composio_entity_id: Option<&str>,
) -> Option<Arc<dyn Tool>> {
    let key = composio_key.filter(|key| !key.is_empty())?;
    Some(Arc::new(ComposioTool::new(
        key,
        composio_entity_id,
        security,
    )))
}

/// Rebuilds `google_workspace` bound to `security`, gated as
/// `all_tools_with_runtime` gates it (config plus runtime shell access).
#[cfg(feature = "tool-google-workspace")]
pub(crate) fn google_workspace_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
    has_shell_access: bool,
) -> Option<Arc<dyn Tool>> {
    if !root_config.google_workspace.enabled {
        return None;
    }
    if !has_shell_access {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "google_workspace: skipped registration because shell access is unavailable"
        );
        return None;
    }
    Some(Arc::new(GoogleWorkspaceTool::new(
        security,
        root_config.google_workspace.allowed_services.clone(),
        root_config.google_workspace.allowed_operations.clone(),
        root_config.google_workspace.credentials_path.clone(),
        root_config.google_workspace.default_account.clone(),
        root_config.google_workspace.rate_limit_per_minute,
        root_config.google_workspace.timeout_secs,
        root_config.google_workspace.audit_log,
    )))
}

/// Outcome of building `microsoft365`, which unlike every other tool here can
/// abort the whole registry: a `client_credentials` flow with no client secret
/// is a fail-fast misconfiguration, not a tool to skip.
#[cfg(feature = "tool-microsoft365")]
pub(crate) enum Microsoft365Registration {
    /// Register this tool.
    Tool(Arc<dyn Tool>),
    /// Not configured, or construction failed - skip it (already logged).
    Skip,
    /// Misconfigured credentials: `all_tools_with_runtime` returns early here.
    AbortRegistry,
}

/// Rebuilds `microsoft365` bound to `security`. Tenant, client and secret are
/// global (`root_config.microsoft365`); the token cache lives next to
/// `config.toml`, falling back to `workspace_dir` only when the config path has
/// no parent - which is why the caller passes the workspace it is building for.
#[cfg(feature = "tool-microsoft365")]
pub(crate) fn microsoft365_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Config,
    workspace_dir: &std::path::Path,
) -> Microsoft365Registration {
    if !root_config.microsoft365.enabled {
        return Microsoft365Registration::Skip;
    }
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
    if tenant_id.is_empty() || client_id.is_empty() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "microsoft365: skipped registration because tenant_id or client_id is empty"
        );
        return Microsoft365Registration::Skip;
    }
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
        return Microsoft365Registration::AbortRegistry;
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
    match Microsoft365Tool::new(resolved, security, cache_dir) {
        Ok(tool) => Microsoft365Registration::Tool(Arc::new(tool)),
        Err(e) => {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "microsoft365: failed to initialize tool"
            );
            Microsoft365Registration::Skip
        }
    }
}

/// Rebuilds `model_routing_config` bound to `security`. Always registered.
pub(crate) fn model_routing_config_tool(
    security: Arc<SecurityPolicy>,
    config: Arc<Config>,
) -> Arc<dyn Tool> {
    Arc::new(ModelRoutingConfigTool::new(config, security))
}

/// Rebuilds `proxy_config` bound to `security`. Always registered.
pub(crate) fn proxy_config_tool(
    security: Arc<SecurityPolicy>,
    config: Arc<Config>,
) -> Arc<dyn Tool> {
    Arc::new(ProxyConfigTool::new(config, security))
}

/// Rebuilds `sessions_history` bound to `security`. The backend is built from
/// the global `config.data_dir` + session-backend setting, so it is the same
/// object for caller and target; only the gate differs.
pub(crate) fn sessions_history_tool(
    security: Arc<SecurityPolicy>,
    backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend>,
) -> Arc<dyn Tool> {
    Arc::new(SessionsHistoryTool::new(backend, security))
}

/// Rebuilds `sessions_send` bound to `security`. Same backend reasoning as
/// [`sessions_history_tool`].
pub(crate) fn sessions_send_tool(
    security: Arc<SecurityPolicy>,
    backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend>,
) -> Arc<dyn Tool> {
    Arc::new(SessionsSendTool::new(backend, security))
}

// ── Factories for IDENTITY_BOUND_TOOL_NAMES ──────────────────────────────
//
// Each function below rebuilds exactly one of the tools from
// `IDENTITY_BOUND_TOOL_NAMES`, gated the same way `all_tools_with_runtime`
// gates it. These bind the CALLER's `agent_alias` (not `workspace_dir`/
// `SecurityPolicy` alone), so a `Bounded` delegate to a cross-profile target
// must rebuild them against the target's own `agent_alias` too.

/// Rebuilds `read_skill` bound to `agent_alias`, gated like
/// `all_tools_with_runtime` gates it (`config.effective_skills_prompt_mode(agent_alias)
/// == Compact`). `None` when not in compact mode. `ReadSkillTool` resolves
/// workspace skills via `config.agent_workspace_dir(agent_alias)`
/// (`skills/mod.rs`'s `load_skills_for_agent_from_config`), so a `Bounded`
/// cross-profile target must get its own alias here, not the caller's.
pub(crate) fn read_skill_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
) -> Option<Arc<dyn Tool>> {
    if !matches!(
        config.effective_skills_prompt_mode(agent_alias),
        zeroclaw_config::schema::SkillsPromptInjectionMode::Compact
    ) {
        return None;
    }
    Some(Arc::new(ReadSkillTool::new(
        config,
        agent_alias.to_string(),
    )))
}

/// Rebuilds `cron_add` bound to `agent_alias` - unconditional in production
/// (`all_tools_with_runtime` never gates it), so this always returns a tool.
/// Jobs created through this tool are stored under `agent_alias` and later
/// run - asynchronously - under that identity's own risk profile
/// (`cron/scheduler.rs` re-derives `SecurityPolicy::for_agent` from the
/// job's stored alias), so a `Bounded` cross-profile target must get its own
/// alias here, not the caller's.
pub(crate) fn cron_add_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    security: Arc<SecurityPolicy>,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    caller_ceiling: Option<Arc<std::sync::OnceLock<Vec<String>>>>,
) -> Arc<dyn Tool> {
    Arc::new(CronAddTool::new_with_runtime(
        config,
        security,
        agent_alias.to_string(),
        runtime,
        caller_ceiling,
    ))
}

/// Rebuilds `cron_update` bound to `agent_alias` - unconditional in
/// production. See [`cron_add_tool`] for why `agent_alias` must be the
/// target's own.
pub(crate) fn cron_update_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    security: Arc<SecurityPolicy>,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
) -> Arc<dyn Tool> {
    Arc::new(CronUpdateTool::new_with_runtime(
        config,
        security,
        agent_alias.to_string(),
        runtime,
        caller_ceiling,
    ))
}

/// Rebuilds `cron_remove` bound to `agent_alias` - unconditional in
/// production. `CronRemoveTool` scopes job-name resolution to
/// `agent_alias`'s own jobs, so a `Bounded` cross-profile target reusing the
/// caller's instance could delete the CALLER's jobs.
pub(crate) fn cron_remove_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    security: Arc<SecurityPolicy>,
    agent_alias: &str,
) -> Arc<dyn Tool> {
    Arc::new(CronRemoveTool::new(
        config,
        security,
        agent_alias.to_string(),
    ))
}

/// Rebuilds `llm_task` bound to `agent_alias`'s OWN model provider.
///
/// `LlmTaskTool` bakes the resolved provider's `api_key` into a field, so
/// reusing the caller's instance hands a `Bounded` target the CALLER's
/// credential and bills its provider. `None` when the target resolves no
/// provider - the tool is then omitted rather than falling back to the
/// caller's, which fails before any network call rather than after.
pub(crate) fn llm_task_tool(
    security: Arc<SecurityPolicy>,
    root_config: &Arc<Config>,
    agent_alias: &str,
) -> Option<Arc<dyn Tool>> {
    let (family, alias, entry) = root_config.resolved_model_provider_for_agent(agent_alias)?;
    let llm_task_model = entry
        .model
        .clone()
        .unwrap_or_else(|| "openai/gpt-4o-mini".to_string());
    let llm_task_runtime_options =
        zeroclaw_providers::provider_runtime_options_for_alias(root_config, family, alias);
    Some(Arc::new(LlmTaskTool::new(
        security,
        Arc::clone(root_config),
        family.to_string(),
        alias.to_string(),
        llm_task_model,
        entry.temperature,
        entry.api_key.clone(),
        llm_task_runtime_options,
    )))
}

/// Rebuilds `cron_list` bound to `agent_alias` - unconditional in
/// production. `CronListTool` enumerates through
/// `cron::list_jobs_by_agent(.., &self.agent_alias)`, so a `Bounded`
/// cross-profile target reusing the caller's instance would be shown the
/// CALLER's schedule instead of its own.
pub(crate) fn cron_list_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
) -> Arc<dyn Tool> {
    Arc::new(CronListTool::new(config, agent_alias.to_string()))
}

/// Rebuilds `cron_run` bound to `agent_alias` - unconditional in production.
/// The most severe of the three: `CronRunTool` resolves the job through
/// `cron::get_job_for_agent(.., &self.agent_alias)` and then EXECUTES it, so
/// a `Bounded` cross-profile target reusing the caller's instance could fire
/// the caller's jobs, which run under the identity stored on the job.
///
/// `binding` is the capabilities the registry being built runs on. A job
/// this tool launches resolves its providers, memory and tools through them,
/// as it does from a registry `RuntimeCapabilities::prepare_registry` bound;
/// `None` leaves the slot empty, which is the config-backed behavior of an
/// unbound registry.
pub(crate) fn cron_run_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    security: Arc<SecurityPolicy>,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
    execution_capability: Option<AgentExecutionCapability>,
    binding: Option<&crate::composition::BoundCapabilities>,
) -> Arc<dyn Tool> {
    let tool = CronRunTool::new_with_runtime_and_capability(
        config,
        security,
        agent_alias.to_string(),
        runtime,
        caller_ceiling,
        execution_capability,
    );
    if let Some(binding) = binding {
        let _ = tool.capabilities_slot().set(binding.clone());
    }
    Arc::new(tool)
}

/// Rebuilds `cron_runs` bound to `agent_alias` - unconditional in production.
/// Reads run history through the same `cron::get_job_for_agent` resolution as
/// [`cron_run_tool`], so the caller's instance exposes the CALLER's run log.
pub(crate) fn cron_runs_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
) -> Arc<dyn Tool> {
    Arc::new(CronRunsTool::new(config, agent_alias.to_string()))
}

/// Rebuilds `schedule` bound to `agent_alias` - unconditional in production.
/// Combines `cron_add`/`cron_remove`-equivalent semantics (create, pause,
/// resume, one-shot) in a single tool; see [`cron_add_tool`] for why
/// `agent_alias` must be the target's own. `ScheduleTool` takes an owned
/// `caller_ceiling` is `Some` wherever the registry being built is bounded by a
/// caller's set: every job this tool creates is a shell job, so the ceiling is
/// applied as a refusal at the create/resume routes rather than stored on the
/// job. `None` is for a registry with no caller above it.
pub(crate) fn schedule_tool(
    security: Arc<SecurityPolicy>,
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
    runtime: Arc<dyn RuntimeAdapter>,
    caller_ceiling: Option<crate::tools::caller_ceiling::CallerCeiling>,
) -> Arc<dyn Tool> {
    Arc::new(ScheduleTool::new_with_runtime(
        security,
        config,
        agent_alias.to_string(),
        runtime,
        caller_ceiling,
    ))
}

/// Rebuilds `send_message_to_peer` bound to `agent_alias` - unconditional in
/// production. `SendMessageToPeerTool` resolves the sender's peer set and
/// channel membership from `agent_alias` (`send_message_to_peer.rs`'s own
/// doc comment: "validates every send against that agent's resolved peer
/// set"), so a `Bounded` cross-profile target reusing the caller's instance
/// could reach the CALLER's peers/channels, not its own.
///
/// The ceiling has to reach here too, same reasoning as `spawn_subagent_tool`
/// below: `execute` starts the RECIPIENT's own turn through
/// `agent::loop_::process_message_shared_with_live_config_and_admission_and_principal`,
/// a fresh registry assembled from the
/// recipient's own full risk profile unless bound — a bounded sender must not
/// be able to hand a peer's turn more than its own sealed ceiling.
///
/// `binding` is the capabilities and principal the registry being built runs
/// on; the recipient's turn resolves through them, as it does from a registry
/// `RuntimeCapabilities::prepare_registry` bound. The slot is read before the
/// turn is detached, so the binding outlives the sender's turn. `None` leaves
/// the slot empty, which is the config-backed behavior of an unbound registry.
pub(crate) fn send_message_to_peer_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
    security: Arc<SecurityPolicy>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
    binding: Option<&crate::composition::BoundCapabilities>,
) -> Arc<dyn Tool> {
    let tool = SendMessageToPeerTool::new_with_live_config_security_and_capability(
        config,
        agent_alias.to_string(),
        live_config,
        security,
        execution_capability,
    )
    .with_caller_ceiling(caller_ceiling);
    if let Some(binding) = binding {
        let _ = tool.capabilities_slot().set(binding.clone());
    }
    Arc::new(tool)
}

/// Rebuilds `spawn_subagent` bound to `agent_alias`/`security` -
/// unconditional in production. The single most severe tool in this class:
/// `SpawnSubagentTool` spawns a SubAgent that synchronously inherits
/// `agent_alias`'s full identity, `SecurityPolicy`, and permissions envelope
/// (its own doc comment: "runs the supplied prompt to completion under the
/// parent's permissions envelope"), and even its own admission check
/// (`config.risk_profile_for_agent(&self.parent_alias)`) is scoped to that
/// alias. A `Bounded` cross-profile target reusing the caller's instance
/// could spawn a SubAgent running arbitrary prompts under the CALLER's full
/// permissions, regardless of the target's own (possibly far more
/// restricted) risk profile. `delegate.rs`'s `Bounded` reconstruction always
/// passes `is_subagent_caller = false`, matching what `independent`-mode
/// delegation already passes when building a target's own registry
/// (`delegate.rs`'s `independent` branch) - `Bounded` delegation is not
/// itself a "subagent" in the depth-1-cap sense this flag guards.
///
/// `binding` is the capabilities and principal the registry being built runs
/// on; the child run resolves through them, as it does from a registry
/// `RuntimeCapabilities::prepare_registry` bound. `None` leaves the slot
/// empty, which is the config-backed behavior of an unbound registry.
///
/// `session_memory` is the route of the registry the tool is built for, and
/// it must be that registry's own: once pinned to an owner's plane for
/// `agent_alias`, the child runs on that plane; while empty, the child opens
/// `agent_alias`'s memory itself, as in an unowned session.
pub(crate) fn spawn_subagent_tool(
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
    security: Arc<SecurityPolicy>,
    is_subagent_caller: bool,
    caller_ceiling: Option<Arc<std::sync::OnceLock<Vec<String>>>>,
    execution_capability: Option<AgentExecutionCapability>,
    binding: Option<&crate::composition::BoundCapabilities>,
    session_memory: Arc<zeroclaw_tools::session_memory::SessionMemoryRoute>,
) -> Arc<dyn Tool> {
    let tool = SpawnSubagentTool::new(config, agent_alias.to_string(), security)
        .with_caller_ceiling(caller_ceiling)
        .with_execution_capability(execution_capability)
        .with_subagent_caller(is_subagent_caller)
        .with_session_memory(session_memory);
    if let Some(binding) = binding {
        let _ = tool.capabilities_slot().set(binding.clone());
    }
    Arc::new(tool)
}

/// Rebuilds `claude_code_runner` bound to `security`, gated like
/// `all_tools_with_runtime` gates it (`root_config.claude_code_runner.enabled`
/// alone - unlike the 4 tools below, it never uses `coding_cli_executor`).
/// `None` when disabled.
#[cfg(feature = "tool-claude-code-runner")]
pub(crate) fn claude_code_runner_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
) -> Option<Arc<dyn Tool>> {
    if !root_config.claude_code_runner.enabled {
        return None;
    }
    let gateway_url = format!(
        "http://{}:{}",
        root_config.gateway.host, root_config.gateway.port
    );
    Some(Arc::new(RateLimitedTool::new(
        ClaudeCodeRunnerTool::new(
            security.clone(),
            root_config.claude_code_runner.clone(),
            gateway_url,
        ),
        security,
    )))
}

/// Rebuilds `claude_code` bound to `security` and the given (already
/// target-resolved) `executor`, gated like `all_tools_with_runtime` gates it
/// (`register_coding_cli_tools && root_config.claude_code.enabled`). `None`
/// when disabled.
#[cfg(feature = "tool-claude-code")]
pub(crate) fn claude_code_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
    register_coding_cli_tools: bool,
    executor: &Arc<dyn zeroclaw_tools::coding_cli::CodingCliExecutor>,
) -> Option<Arc<dyn Tool>> {
    if !(register_coding_cli_tools && root_config.claude_code.enabled) {
        return None;
    }
    Some(Arc::new(RateLimitedTool::new(
        ClaudeCodeTool::new_with_executor(
            security.clone(),
            root_config.claude_code.clone(),
            executor.clone(),
        ),
        security,
    )))
}

/// Rebuilds `codex_cli` - see [`claude_code_tool`] above for the shared
/// gating/wiring rationale.
#[cfg(feature = "tool-codex-cli")]
pub(crate) fn codex_cli_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
    register_coding_cli_tools: bool,
    executor: &Arc<dyn zeroclaw_tools::coding_cli::CodingCliExecutor>,
) -> Option<Arc<dyn Tool>> {
    if !(register_coding_cli_tools && root_config.codex_cli.enabled) {
        return None;
    }
    Some(Arc::new(RateLimitedTool::new(
        CodexCliTool::new_with_executor(
            security.clone(),
            root_config.codex_cli.clone(),
            executor.clone(),
        ),
        security,
    )))
}

/// Rebuilds `opencode_cli` - see [`claude_code_tool`] above.
#[cfg(feature = "tool-opencode-cli")]
pub(crate) fn opencode_cli_tool(
    security: Arc<SecurityPolicy>,
    root_config: &zeroclaw_config::schema::Config,
    register_coding_cli_tools: bool,
    executor: &Arc<dyn zeroclaw_tools::coding_cli::CodingCliExecutor>,
) -> Option<Arc<dyn Tool>> {
    if !(register_coding_cli_tools && root_config.opencode_cli.enabled) {
        return None;
    }
    Some(Arc::new(RateLimitedTool::new(
        OpenCodeCliTool::new_with_executor(
            security.clone(),
            root_config.opencode_cli.clone(),
            executor.clone(),
        ),
        security,
    )))
}
/// The registered session-data tools that address other sessions. Each
/// requires an unrestricted principal; tests use the names to check that a
/// non-admin registry holds none of them.
#[cfg(test)]
pub(crate) const SESSION_DATA_TOOL_NAMES: &[&str] =
    &["sessions_list", "sessions_history", "sessions_send"];

#[cfg(test)]
pub(crate) fn register_skill_tools(
    tools_registry: &mut Vec<Box<dyn Tool>>,
    skills: &[crate::skills::Skill],
    security: Arc<SecurityPolicy>,
) {
    register_skill_tools_with_context(tools_registry, skills, security, &[]);
}

/// Register skill-defined tools with full context for builtin kinds.
/// `unfiltered_registry` provides the pre-policy tool list for `kind = "builtin"`
/// delegation.
#[cfg(test)]
pub(crate) fn register_skill_tools_with_context(
    tools_registry: &mut Vec<Box<dyn Tool>>,
    skills: &[crate::skills::Skill],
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
    skills: &[crate::skills::Skill],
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
    skills: &[crate::skills::Skill],
    security: Arc<SecurityPolicy>,
    unfiltered_registry: &[Arc<dyn Tool>],
    runtime: Arc<dyn RuntimeAdapter>,
    nat64_prefixes: Option<&[zeroclaw_infra::net_guard::Nat64Prefix]>,
) {
    if skills.is_empty() {
        return;
    }

    let policy = Arc::clone(&security);
    let skill_tools = crate::skills::skills_to_tools_with_context_and_runtime_optional_nat64(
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
    skills: &[crate::skills::Skill],
    policy: &SecurityPolicy,
    name: impl Fn(&T) -> &str,
    mut register: impl FnMut(T),
) {
    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
    late_tool_search_observer::record(
        "skill-snapshot",
        "batch",
        existing_names.len(),
        skill_tools.len(),
    );
    let mut registered = 0;
    for tool in skill_tools {
        if existing_names.contains(name(&tool)) {
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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
) -> Vec<Arc<dyn Tool>> {
    let admit = |name: &str| policy.is_none_or(|p| p.is_tool_allowed(name));
    let mut out: Vec<Arc<dyn Tool>> = Vec::new();
    if admit("mcp_resources") {
        out.push(Arc::new(McpResourcesTool::new(Arc::clone(registry))));
    }
    if admit("mcp_prompts") {
        out.push(Arc::new(McpPromptsTool::new(Arc::clone(registry))));
    }
    out
}

pub const BUILTIN_TOOL_INTEGRATIONS: &[(&str, &str)] = &[
    ("Shell", "Terminal command execution"),
    ("File System", "Read/write files"),
    ("Weather", "Forecasts & conditions (wttr.in)"),
    (
        "Spawn SubAgent",
        "Spawn an ephemeral SubAgent that inherits this agent's identity",
    ),
];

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
    /// Pre-boxed Arcs of every tool (before policy filter). Used by
    /// skill-scoped builtin elevation to resolve targets at registration.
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
    pub(crate) delegate_tool: Option<Arc<DelegateTool>>,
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
    routed: std::sync::OnceLock<Arc<dyn Memory>>,
    operation_started: parking_lot::Mutex<bool>,
}

impl NativeMemoryBinding {
    fn new(original: Arc<dyn Memory>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            original,
            security,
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
pub(crate) struct NativeMemoryOrigins(Arc<parking_lot::Mutex<MemoryOriginRecords>>);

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
        // This convenience wrapper has no per-run allowlist by construction. A
        // caller that runs under a ceiling must use `all_tools_with_runtime`
        // directly and hand it the handle, or its scheduler tools will persist
        // jobs outside the bound.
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
    let sandbox_extra_roots = crate::security::SandboxExtraRoots {
        read_write: security.allowed_roots.clone(),
        read_only: security.allowed_roots_read_only.clone(),
        write_only: security.allowed_roots_write_only.clone(),
    };
    let sandbox = create_sandbox(
        &sandbox_cfg,
        root_config.runtime.kind,
        Some(&security.workspace_dir),
        &sandbox_extra_roots,
    );
    // Built through `build_sandboxed_shell_tool` rather than
    // `ShellTool::new_with_sandbox` directly, so this production seam and
    // `delegate.rs`'s `Bounded` cross-profile target rebuild share ONE
    // assembly step - sandbox, the `shell_timeout_secs == 0 -> global
    // default` contract, and persistent writes - and cannot silently
    // diverge on it.
    let shell_tool = build_sandboxed_shell_tool(
        security,
        runtime,
        sandbox.clone(),
        root_config.shell_tool.timeout_secs,
    );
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

/// The TLS coherence witness for one plugin instance, over the inputs read from
/// the same locked config view as its policy or its frame's values. The keyed
/// derivation lives in `zeroclaw_plugins`; this only hands over those inputs.
#[cfg(feature = "plugins-wasm")]
fn plugin_tls_config_witness(
    config: &Config,
    instance_key: &str,
) -> Result<zeroclaw_plugins::egress::TlsConfigWitness, zeroclaw_plugins::error::PluginError> {
    let mut entries = config
        .plugins
        .entries
        .iter()
        .filter(|entry| entry.name == instance_key);
    let entry = entries.next();
    if entries.next().is_some() {
        return Err(zeroclaw_plugins::error::PluginError::InvalidConfig(
            "plugin TLS coherence inputs are unavailable".to_string(),
        ));
    }
    // Borrow sorted values: no plaintext serialization buffer is built.
    let values = entry.map(|entry| {
        entry
            .config
            .iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    });
    zeroclaw_plugins::egress::TlsConfigWitness::derive(&(
        instance_key,
        entry.map(|entry| {
            (
                &entry.egress_hosts,
                &entry.egress_allow_private,
                &entry.tls_profiles,
            )
        }),
        values,
        &config.security.nat64_prefixes,
        config.plugins.limits.max_connections_per_instance,
    ))
}

/// One plugin instance's egress policy, read from canonical config at use time.
///
/// `instance_key` is the instance's
/// [`PluginInstanceScope::config_entry_key`][key] — the very same
/// `plugins.entries[].name` that [`plugin_config_values`] resolves against, so
/// a single row carries both an instance's config and its granted reach.
///
/// The operator's `plugins.entries[].egress_hosts` is the only source of reach.
/// The deployment's NAT64 prefixes and connection ceiling are read from the same
/// config so a plugin and a built-in tool cannot classify one answer set
/// differently.
///
/// [key]: zeroclaw_plugins::instance::PluginInstanceScope::config_entry_key
#[cfg(feature = "plugins-wasm")]
fn plugin_egress_policy(
    config: &Config,
    instance_key: &str,
    may_read_config: bool,
) -> Result<zeroclaw_plugins::egress::EgressPolicy, zeroclaw_plugins::egress::EgressError> {
    use zeroclaw_plugins::egress::{
        EgressError, EgressPolicy, TlsClientIdentity, TlsProfile, TlsProfileName,
    };
    let (hosts, allow_private) = config.plugins.entry_egress(instance_key);
    let profiles = config
        .plugins
        .entry_tls_profiles(instance_key)
        .into_iter()
        .map(|profile| {
            let secret = |field: &str, name: Option<String>| {
                name.map(|name| {
                    zeroclaw_api::plugin_key::SecretPropertyRef::parse(name).map_err(|_| {
                        EgressError::InvalidTlsProfile {
                            profile: profile.name.clone(),
                            reason: format!("{field} is not a portable secret property"),
                        }
                    })
                })
                .transpose()
            };
            let custom_ca = secret("custom_ca_secret", profile.custom_ca_secret.clone())?;
            let certificate = secret(
                "client_certificate_secret",
                profile.client_certificate_secret.clone(),
            )?;
            let private_key = secret(
                "client_private_key_secret",
                profile.client_private_key_secret.clone(),
            )?;
            let identity = match (certificate, private_key) {
                (Some(certificate), Some(private_key)) => {
                    Some(TlsClientIdentity::new(certificate, private_key))
                }
                (None, None) => None,
                _ => {
                    return Err(EgressError::InvalidTlsProfile {
                        profile: profile.name.clone(),
                        reason: "client certificate and private key must be set together"
                            .to_string(),
                    });
                }
            };
            TlsProfile::new(
                TlsProfileName::new(profile.name.clone())?,
                &profile.hosts,
                profile.system_roots,
                custom_ca,
                identity,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    EgressPolicy::new(
        &hosts,
        &allow_private,
        &config.security.nat64_prefixes,
        config.plugins.limits.max_connections_per_instance,
    )?
    .with_tls_profiles(profiles)
    .and_then(|policy| {
        // Permissionless transports must not inspect the material inputs merely
        // to authorize a destination. Materialization will fail closed later.
        if !may_read_config {
            return Ok(policy);
        }
        let witness = plugin_tls_config_witness(config, instance_key)
            .map_err(|error| EgressError::PolicyUnavailable(error.to_string()))?;
        Ok(policy.with_tls_config_witness(witness))
    })
}

/// The one host-owned egress authority shared by every plugin instance in a
/// registry.
///
/// It resolves a *view* of canonical config at the moment each request is made
/// rather than snapshotting one here, so an operator edit takes effect without
/// re-instantiating the guest. The live handle is preferred; one-shot callers
/// that have none fall back to the documented `root_config` snapshot.
///
/// A fresh service is built per registry, and that is deliberately fine: the
/// per-instance connection budget does *not* live in the service. It lives in
/// `zeroclaw_plugins::egress`'s process-wide registry, keyed by canonical
/// instance identity, so the agent loop, the gateway, the channels
/// orchestrator, and the delegate tool spend one ceiling between them rather
/// than one each.
///
/// Egress and config resolve the **same** `[[plugins.entries]]` row: both key on
/// the instance's `config_entry_key()` (the opaque `zpi1_` instance key), never
/// on the package name or the raw binding. Keying egress by the binding would
/// miss the row `zeroclaw plugin install` seeds and deny every destination the
/// operator granted.
#[cfg(feature = "plugins-wasm")]
pub(crate) fn plugin_egress_service(
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
) -> zeroclaw_plugins::egress::EgressHostService {
    zeroclaw_plugins::egress::EgressHostService::new(
        zeroclaw_plugins::egress::EgressPolicyResolver::new(move |scope| {
            let instance_key = scope.id().config_entry_key().map_err(|error| {
                zeroclaw_plugins::egress::EgressError::PolicyUnavailable(error.to_string())
            })?;
            let may_read_config = scope
                .grants()
                .allows(zeroclaw_plugins::PluginPermission::ConfigRead);
            match live_config.as_ref() {
                Some(handle) => {
                    plugin_egress_policy(&handle.read(), &instance_key, may_read_config)
                }
                None => plugin_egress_policy(&config, &instance_key, may_read_config),
            }
        }),
    )
}

/// The secret properties an instance's TLS profiles reference.
///
/// That material (a CA bundle, a client certificate and its private key) is
/// read by the host when it builds a TLS connection. Resolved config marks it
/// host-only so the guest's `secrets` import cannot return it. A reference that
/// is not a portable property name is skipped here: the egress policy rejects
/// the profile, and no secret by that name can be resolved.
#[cfg(feature = "plugins-wasm")]
fn plugin_tls_secret_properties(
    config: &Config,
    instance_key: &str,
) -> Vec<zeroclaw_api::plugin_key::SecretPropertyRef> {
    config
        .plugins
        .entry_tls_profiles(instance_key)
        .into_iter()
        .flat_map(|profile| {
            [
                profile.custom_ca_secret,
                profile.client_certificate_secret,
                profile.client_private_key_secret,
            ]
        })
        .flatten()
        .filter_map(|name| zeroclaw_api::plugin_key::SecretPropertyRef::parse(name).ok())
        .collect()
}

#[cfg(feature = "plugins-wasm")]
fn plugin_config_values(
    config: &Config,
    instance_key: &str,
    package: &str,
) -> Result<Option<HashMap<String, String>>, zeroclaw_plugins::error::PluginError> {
    config
        .plugins
        .entry_config(instance_key)
        .map(|configured| configured.cloned())
        .map_err(|_| {
            zeroclaw_plugins::error::PluginError::InvalidConfig(format!(
                "plugin '{package}' has duplicate config entries for its instance key"
            ))
        })
}

/// Resolve one plugin instance's configuration from canonical config: the row
/// under `config_entry_key`, validated by
/// [`zeroclaw_plugins::config::resolve_plugin_config_from`] under `scope`, with
/// the instance's TLS secret material reserved for the host and the TLS
/// coherence witness of the same config view.
///
/// This is the runtime's whole per-instance config check. The host services'
/// resolver runs it for every instance the runtime constructs, and
/// [`crate::plugin_runtime::tool_instance_config_verdict`] runs it for a
/// report, so the two cannot disagree. `read` yields the config view; it is
/// called at most once, after the schema and grant checks that need no values.
#[cfg(feature = "plugins-wasm")]
pub(crate) fn resolve_instance_config<C: std::ops::Deref<Target = Config>>(
    manifest: &zeroclaw_plugins::PluginManifest,
    scope: &zeroclaw_plugins::instance::PluginInstanceScope,
    config_entry_key: &str,
    read: impl FnOnce() -> C,
) -> Result<zeroclaw_plugins::config::ResolvedPluginConfig, zeroclaw_plugins::error::PluginError> {
    let package = scope.id().package();
    // Filled from the same config view the values come from, so the reserved
    // set and the secrets it withholds share one revision.
    let mut host_only = Vec::new();
    let mut witness = None;
    let resolved = zeroclaw_plugins::config::resolve_plugin_config_from(manifest, scope, || {
        let config = read();
        witness = Some(plugin_tls_config_witness(&config, config_entry_key)?);
        host_only = plugin_tls_secret_properties(&config, config_entry_key);
        plugin_config_values(&config, config_entry_key, package)
    })?;
    let resolved = resolved.reserve_for_host(host_only);
    // A schema permitted to withhold config does not invoke the source
    // closure. Preserve that empty view; it cannot materialize TLS secrets.
    Ok(match witness {
        Some(witness) => resolved.with_tls_config_witness(witness),
        None => resolved,
    })
}

#[cfg(feature = "plugins-wasm")]
pub(crate) fn plugin_host_services(
    host: Arc<zeroclaw_plugins::host::PluginHost>,
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
) -> zeroclaw_plugins::services::PluginHostServices {
    build_plugin_host_services(host, config, live_config, None)
}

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
    let services = build_plugin_host_services(host, config, live_config, Some(backend));
    (services, slot)
}

#[cfg(feature = "plugins-wasm")]
fn build_plugin_host_services(
    host: Arc<zeroclaw_plugins::host::PluginHost>,
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    wake: Option<plugin_wake::RuntimeAgentWakeBackend>,
) -> zeroclaw_plugins::services::PluginHostServices {
    let data_dir = config.data_dir.clone();
    let config_dir = config
        .config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    // A live daemon handle and a fallback snapshot are mutually exclusive in
    // the long-lived service, so the resolver never retains two config sources.
    let fallback_config = live_config.is_none().then_some(config);
    let config = zeroclaw_plugins::config::PluginConfigResolver::new(move |scope| {
        let package = scope.id().package();
        let config_entry_key = scope.id().config_entry_key()?;
        let manifest = host
            .manifest(package)
            .ok_or_else(|| zeroclaw_plugins::error::PluginError::NotFound(package.to_string()))?;
        if let Some(live_config) = &live_config {
            // Transient per-call view: schema/grant checks happen before this
            // access, and the global lock is released before guest setup.
            resolve_instance_config(manifest, scope, &config_entry_key, || live_config.read())
        } else {
            let config = fallback_config.as_ref().ok_or_else(|| {
                zeroclaw_plugins::error::PluginError::InvalidConfig(
                    "plugin config source is unavailable".to_string(),
                )
            })?;
            resolve_instance_config(manifest, scope, &config_entry_key, || &**config)
        }
    });
    let state = zeroclaw_plugins::services::PluginStateService::new(
        crate::plugin_state::PluginStateStore::new(&data_dir, &config_dir),
    );
    let services = zeroclaw_plugins::services::PluginHostServices::new(config, state);
    match wake {
        Some(backend) => {
            services.with_wake(zeroclaw_plugins::services::AgentWakeService::new(backend))
        }
        None => services,
    }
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
    sop_engine: Option<Arc<Mutex<SopEngine>>>,
    sop_audit: Option<Arc<SopAuditLogger>>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    // Forwarded verbatim to `all_tools_with_runtime_and_acp_sessions` — see its
    // own doc-comment on this parameter for why it matters.
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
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
        caller_ceiling,
    )
}

/// Build the registry on its dedicated stack with lifecycle and ACP context.
#[allow(
    clippy::implicit_hasher,
    clippy::too_many_arguments,
    clippy::type_complexity
)]
pub(crate) fn all_tools_with_runtime_context(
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
    sop_engine: Option<Arc<Mutex<SopEngine>>>,
    sop_audit: Option<Arc<SopAuditLogger>>,
    // Live config handle for `send_via` peer-group authority. `Some` from the
    // channel daemon (so reloads take effect); `None` for one-shot / non-channel
    // callers, which fall back to a snapshot of `root_config`.
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    acp_sessions: Option<AcpSessionReadView>,
    // The per-run caller ceiling, when this registry is being built for a loop
    // that has one. A per-run context fact the tools themselves need, in the
    // same shape and for the same reason as `is_subagent_caller` above.
    //
    // `caller_allowed` alone is not enough for the tools that hand work to a
    // LATER or SEPARATE execution: it decides which tools the loop is offered,
    // but what those tools carry outlives the turn's filtering.
    //
    // Two consumers here, and both must get it — a loop that holds one of them
    // because the ceiling admits it would otherwise hand the next execution the
    // owning agent's full registry:
    //
    // - `cron_add` / `cron_update` / `cron_run`: a job's stored `allowed_tools`
    //   is what the scheduler replays from, so they need the ceiling's VALUE to
    //   cap what they persist and to refuse launching outside it.
    // - `spawn_subagent`: it re-enters `agent::run` for the child, and passes
    //   this ceiling as that run's per-run allowlist. Without it the child is
    //   assembled from the target's own profile — including for a REPLAYED cron
    //   job, whose own turn is correctly filtered and whose child would not be.
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
) -> anyhow::Result<AllToolsResult> {
    let owner = memory.principal_scope();
    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
    let late_trace = late_tool_search_observer::capture();
    let builder = move || {
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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
            caller_ceiling,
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
    sop_engine: Option<Arc<Mutex<SopEngine>>>,
    sop_audit: Option<Arc<SopAuditLogger>>,
    // Live config handle for `send_via` peer-group authority. `Some` from the
    // channel daemon (so reloads take effect); `None` for one-shot / non-channel
    // callers, which fall back to a snapshot of `root_config`.
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    acp_sessions: Option<AcpSessionReadView>,
    // Forwarded to `all_tools_with_runtime_context`: the per-run caller ceiling
    // the scheduler / `spawn_subagent` / `send_message_to_peer` tools carry.
    // `None` when this registry has no caller above it.
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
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
        caller_ceiling,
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
    sop_engine: Option<Arc<Mutex<SopEngine>>>,
    sop_audit: Option<Arc<SopAuditLogger>>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    // See the doc-comment on this parameter on `all_tools_with_runtime_context`.
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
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
        caller_ceiling,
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
    sop_engine: Option<Arc<Mutex<SopEngine>>>,
    sop_audit: Option<Arc<SopAuditLogger>>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    acp_sessions: Option<AcpSessionReadView>,
    // See the doc-comment on this same parameter on
    // `all_tools_with_runtime_and_acp_sessions`, which forwards it here
    // verbatim through the builder closure above.
    caller_ceiling: Option<caller_ceiling::CallerCeiling>,
) -> anyhow::Result<AllToolsResult> {
    #[cfg(feature = "tools-external")]
    let browser_config = _browser_config;
    let has_shell_access = runtime.has_shell_access();
    let persistent_writes = runtime.has_filesystem_access();
    let register_coding_cli_tools = has_shell_access && persistent_writes;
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
    // One route for the tools here that start memory work of their own; the
    // sealed registry pins it when its session is pinned to an owner.
    let session_memory = Arc::new(zeroclaw_tools::session_memory::SessionMemoryRoute::default());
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
            Arc::new(NativeMemoryBinding::new(
                Arc::clone(&memory),
                Arc::clone(security),
            ))
        });
        native_memory.binding = Arc::downgrade(binding);
        memory_origins.construct(kind, binding)
    };
    let mut tool_arcs: Vec<Arc<dyn Tool>> = Vec::new();
    let mut reserved_host_names = std::collections::HashSet::new();
    reserve_deferred_host_names(root_config, &mut reserved_host_names);
    macro_rules! select_tool {
        ($name:expr) => {
            select_declared_builtin_tool(&root_config.tools, &mut reserved_host_names, $name)
        };
    }
    macro_rules! register_tool {
        ($name:expr, $constructor:expr) => {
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
            Arc::new(RateLimitedTool::new(
                shell_tool
                    .with_timeout_secs(if security.shell_timeout_secs > 0 {
                        security.shell_timeout_secs
                    } else {
                        root_config.shell_tool.timeout_secs
                    })
                    .with_shared_tui_env(tui_env.clone())
                    .with_persistent_writes(persistent_writes),
                security.clone(),
            ))
        );
    } else {
        // No shell on this runtime: keep the name reserved so a plugin cannot
        // claim it, but expose no tool that could only fail.
        let _ = select_tool!("shell");
    }
    register_tool!(
        "file_read",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileReadTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
            ),
            security.clone(),
        ))
    );
    register_tool!(
        "deliver_file",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(DeliverFileTool::new(security.clone()), security.clone()),
            security.clone(),
        ))
    );
    register_tool!(
        "file_write",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileWriteTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
            ),
            security.clone(),
        ))
    );
    register_tool!(
        "file_edit",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(
                FileEditTool::new_with_persistence(security.clone(), persistent_writes),
                security.clone(),
            ),
            security.clone(),
        ))
    );
    register_tool!(
        "glob_search",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(GlobSearchTool::new(security.clone()), security.clone()),
            security.clone(),
        ))
    );
    register_tool!(
        "content_search",
        Arc::new(RateLimitedTool::new(
            PathGuardedTool::new(ContentSearchTool::new(security.clone()), security.clone()),
            security.clone(),
        ))
    );
    // The three scheduler tools carry the loop's own ceiling so a job a bounded
    // chain stores cannot outlive it with a wider tool set than the chain held.
    register_tool!(
        "cron_add",
        Arc::new(CronAddTool::new_with_runtime(
            config.clone(),
            security.clone(),
            agent_alias,
            runtime.clone(),
            caller_ceiling.clone(),
        ))
    );
    register_tool!(
        "cron_list",
        Arc::new(CronListTool::new(config.clone(), agent_alias))
    );
    register_tool!(
        "cron_remove",
        Arc::new(CronRemoveTool::new(
            config.clone(),
            security.clone(),
            agent_alias,
        ))
    );
    register_tool!(
        "cron_update",
        Arc::new(CronUpdateTool::new_with_runtime(
            config.clone(),
            security.clone(),
            agent_alias,
            runtime.clone(),
            caller_ceiling.clone(),
        ))
    );
    register_tool!("cron_run", {
        let tool = CronRunTool::new_with_runtime_and_capability(
            config.clone(),
            security.clone(),
            agent_alias,
            runtime.clone(),
            caller_ceiling.clone(),
            execution_capability.clone(),
        );
        capability_slots.push(tool.capabilities_slot());
        Arc::new(tool)
    });
    register_tool!(
        "cron_runs",
        Arc::new(CronRunsTool::new(config.clone(), agent_alias))
    );
    register_tool!("memory_store", construct_memory(NativeMemoryKind::Store));
    register_tool!("memory_recall", construct_memory(NativeMemoryKind::Recall));
    register_tool!("memory_forget", construct_memory(NativeMemoryKind::Forget));
    register_tool!("memory_export", construct_memory(NativeMemoryKind::Export));
    register_tool!("memory_purge", construct_memory(NativeMemoryKind::Purge));
    // `schedule` creates shell-only jobs, so it needs a shell like `shell` does.
    if has_shell_access {
        register_tool!(
            "schedule",
            Arc::new(ScheduleTool::new_with_runtime(
                security.clone(),
                Arc::clone(&root_config_shared),
                agent_alias,
                runtime.clone(),
                caller_ceiling.clone(),
            ))
        );
    } else {
        let _ = select_tool!("schedule");
    }
    // `spawn_subagent` and `send_message_to_peer` carry the ceiling as well:
    // passing `None` here would cap what a bounded chain can persist and then
    // hand the replay an uncapped way to spawn or relay out of it. Both take it
    // through an optional builder, so the compiler does not force it.
    register_tool!("spawn_subagent", {
        let tool = SpawnSubagentTool::new(
            Arc::clone(&root_config_shared),
            agent_alias,
            security.clone(),
        )
        .with_caller_ceiling(caller_ceiling.clone())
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
        )
        .with_caller_ceiling(caller_ceiling.clone());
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

    let effective_skills =
        crate::skills::load_skills_for_agent_from_config(root_config, agent_alias);
    if crate::skills::skills_require_read_tool(
        &effective_skills,
        root_config.effective_skills_prompt_mode(agent_alias),
    ) && select_tool!("read_skill")
    {
        // ReadSkillTool holds full config to resolve the effective set again at
        // call time: workspace skills, open-skills, agent-bound bundles,
        // plugin skills, and embedded built-ins.
        register_tool!(
            "read_skill",
            Arc::new(ReadSkillTool::new(config.clone(), agent_alias.to_string(),))
        );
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
                tool_arcs.push(Arc::new(tool));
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
                tool_arcs.push(Arc::new(RateLimitedTool::new(tool, security.clone())));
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
                tool_arcs.push(Arc::new(RateLimitedTool::new(tool, security.clone())));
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
        match A2aHttpClient::new(
            live,
            root_config.a2a.client.request_timeout_secs,
            a2a_zeroclaw_dir,
            root_config.secrets.encrypt,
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

    if let Some(tool) = web_fetch_tool(security.clone(), web_fetch_config, root_config) {
        tool_arcs.push(tool);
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
                tool_arcs.push(Arc::new(tool));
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
            Arc::new(RateLimitedTool::new(
                WebSearchTool::new_with_config_and_anysearch_override(
                root_config.web_search.search_provider.clone(),
                root_config.web_search.brave_api_key.clone(),
                root_config.web_search.tavily_api_key.clone(),
                root_config.web_search.jina_api_key.clone(),
                root_config
                    .pre_override_snapshots
                    .contains_key("web_search.anysearch_api_key")
                    .then(|| root_config.web_search.anysearch_api_key.clone()),
                root_config.web_search.searxng_instance_url.clone(),
                root_config.web_search.max_results,
                root_config.web_search.timeout_secs,
                root_config.config_path.clone(),
                root_config.secrets.encrypt,
            )
            .with_serply_api_key_override(serply_api_key_override(root_config))
            // The loader applies `ZEROCLAW_web_search__keenable_api_key` in
            // memory only. Without handing it over, the tool would reread
            // `config.toml` and miss an env-only key, or send a stored key
            // that a blank override was meant to suppress.
            .with_keenable_api_key_override(WebSearchTool::keenable_api_key_override(
                root_config,
            ))
            .with_firecrawl_api_key_override(WebSearchTool::firecrawl_api_key_override(
                root_config,
            )),
                security.clone(),
            ))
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

    if any_coding_cli_tool_enabled(root_config) && !register_coding_cli_tools {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "coding_cli: skipped registration because runtime shell or filesystem access is unavailable"
        );
    }

    // Claude Code delegation tool
    #[cfg(not(feature = "tool-claude-code"))]
    warn_tool_compiled_out(
        root_config,
        zeroclaw_config::opt_in_tools::OptInTool::ClaudeCode,
    );
    #[cfg(feature = "tool-claude-code")]
    if root_config.claude_code.enabled && register_coding_cli_tools && select_tool!("claude_code") {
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
    if root_config.codex_cli.enabled && register_coding_cli_tools && select_tool!("codex_cli") {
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
    if root_config.opencode_cli.enabled && register_coding_cli_tools && select_tool!("opencode_cli")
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
            PathGuardedTool::new(ImageInfoTool::new(security.clone()), security.clone()),
            security.clone(),
        ))
    );

    if [
        "sessions_current",
        "sessions_list",
        "sessions_history",
        "sessions_send",
    ]
    .iter()
    .map(|name| select_tool!(name))
    .fold(false, |selected, enabled| selected | enabled)
        && let Ok(backend) =
            zeroclaw_infra::make_session_backend(&config.data_dir, &config.channels.session_backend)
    {
        if let Some(acp_sessions) = acp_sessions {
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
                "sessions_send",
                Arc::new(SessionsSendTool::with_acp_sessions(
                    backend,
                    security.clone(),
                    acp_sessions,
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
                "sessions_send",
                Arc::new(SessionsSendTool::new(backend, security.clone()))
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
            Ok(tool) => tool_arcs.push(Arc::new(tool)),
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
        register_tool!(
            "sop_list",
            Arc::new(SopListTool::new(Arc::clone(sop_engine)))
        );
        // Under a ceiling a run that would park is cancelled, so the initiating
        // agent (who a parked run resumes as, with its full policy and no
        // ceiling) is recorded only without one. `rebound_with_ceiling` does the
        // same: if a cancellation cannot be persisted, an unowned run fails
        // closed at resume instead of running as the caller.
        let sop_initiator = if caller_ceiling.is_none() {
            agent_alias
        } else {
            ""
        };
        if let Some(ref sop_audit) = sop_audit {
            // `sop_execute` and `sop_advance` can leave a run parked for an
            // external resume that no ceiling follows, so under a ceiling they
            // cancel it (see their `caller_ceiling` guards). Every registry
            // built here with a ceiling - a restricted `run` (and with it a
            // `spawn_subagent` child or a cron-fired job) and a peer relay -
            // gets that guard, not only the bounded delegate rebuild. A SOP
            // step turn never holds these two tools: `SOP_CONTROL_TOOLS`
            // excludes them by name.
            // The audit logger follows the session too: once it is pinned to an
            // owner, run payloads and step outputs are audited on that owner's
            // plane rather than through the shared logger captured here.
            register_tool!(
                "sop_execute",
                Arc::new(
                    SopExecuteTool::new(Arc::clone(sop_engine))
                        .with_audit(Arc::clone(sop_audit))
                        .with_session_memory(Arc::clone(&session_memory))
                        .with_initiator(sop_initiator)
                        .with_caller_ceiling(caller_ceiling.clone()),
                )
            );
            register_tool!(
                "sop_advance",
                Arc::new(
                    SopAdvanceTool::new(Arc::clone(sop_engine))
                        .with_audit(Arc::clone(sop_audit))
                        .with_session_memory(Arc::clone(&session_memory))
                        .with_caller_ceiling(caller_ceiling.clone()),
                )
            );
            register_tool!(
                "sop_approve",
                Arc::new(
                    SopApproveTool::new(Arc::clone(sop_engine))
                        .with_agent_alias(agent_alias)
                        .with_audit(Arc::clone(sop_audit))
                        .with_session_memory(Arc::clone(&session_memory)),
                )
            );
        } else {
            register_tool!(
                "sop_execute",
                Arc::new(
                    SopExecuteTool::new(Arc::clone(sop_engine))
                        .with_session_memory(Arc::clone(&session_memory))
                        .with_initiator(sop_initiator)
                        .with_caller_ceiling(caller_ceiling.clone()),
                )
            );
            register_tool!(
                "sop_advance",
                Arc::new(
                    SopAdvanceTool::new(Arc::clone(sop_engine))
                        .with_session_memory(Arc::clone(&session_memory))
                        .with_caller_ceiling(caller_ceiling.clone()),
                )
            );
            register_tool!(
                "sop_approve",
                Arc::new(
                    SopApproveTool::new(Arc::clone(sop_engine))
                        .with_session_memory(Arc::clone(&session_memory))
                        .with_agent_alias(agent_alias),
                )
            );
        }
        register_tool!(
            "sop_status",
            Arc::new(
                SopStatusTool::new(Arc::clone(sop_engine))
                    .with_session_memory(Arc::clone(&session_memory))
                    .with_collector(crate::sop::SopMetricsCollector::shared()),
            )
        );
        if root_config.sop.procedural_memory_enabled {
            register_tool!(
                "sop_workshop",
                Arc::new(
                    SopWorkshopTool::new(Arc::clone(sop_engine), root_config.install_root_dir())
                        .with_caller_ceiling(caller_ceiling.clone()),
                )
            );
        }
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
    register_tool!(
        "git_forge",
        Arc::new(GitForgeTool::new(
            security.clone(),
            Arc::clone(&reaction_handle)
        ))
    );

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
        register_tool!(
            "send_via",
            Arc::new(SendViaTool::new(
                security.clone(),
                ask_user_tool_handle,
                agent_peer_groups,
            ))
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
                    unfiltered_tool_arcs: tool_arcs,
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
                Ok(tool) => tool_arcs.push(Arc::new(tool)),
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
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("knowledge-open", "actual", 0, 0);
        let db_path = root_config.knowledge.resolved_db_path();
        match zeroclaw_memory::knowledge_graph::KnowledgeGraph::new(
            &db_path,
            root_config.knowledge.max_nodes,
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
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record(
                "delegate-snapshot",
                "original",
                late_tool_search_observer::arc_id(&parent_tools),
                tool_arcs.len(),
            );
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            late_tool_search_observer::record("constructor-enter", "delegate", 0, 0);
            let delegate_tool = DelegateTool::new_with_options(
            delegate_agents,
            delegate_global_credential.clone(),
            security.clone(),
            provider_runtime_options.clone(),
        )
        .with_owned_parent_tools(Arc::clone(&parent_tools), memory_origins.clone())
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
        .with_shared_tui_env(tui_env.clone())
        // `with_root_config` above is only a snapshot. Delegated targets get
        // their own nested registry, whose plugin tools and `send_via`
        // authority resolve per execution; without the shared handle they would
        // resolve against that snapshot forever. Same contract as the
        // `live_config` argument this function received.
        .with_live_config(live_config.clone())
        // The caller's live channel handles: a bounded target's channel tools
        // are rebuilt against its own policy but must keep answering on these
        // very maps, which the daemon binds to real channels after this point.
        .with_channel_handles(DelegateChannelHandles {
            poll: Some(Arc::clone(&poll_handle)),
            reaction: Some(Arc::clone(&reaction_handle)),
            channel_room: channel_room_handle.as_ref().cloned(),
            ask_user: ask_user_handle.as_ref().cloned(),
            escalate: escalate_handle.as_ref().cloned(),
        })
        .with_execution_capability(execution_capability.clone())
        .with_caller_alias(agent_alias);
            capability_slots.push(delegate_tool.capabilities_slot());
            let delegate_tool = Arc::new(delegate_tool);
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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
                        Some(agent_alias),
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
        unfiltered_tool_arcs: tool_arcs,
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
    })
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
    caller_alias: Option<&str>,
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

        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        late_tool_search_observer::record("wasm-probe-enter", &package, 0, 0);
        let tool = zeroclaw_plugins::wasm_tool::WasmTool::from_wasm(
            component.clone(),
            scope,
            services.clone(),
            plugin_limits,
            egress.clone(),
        )
        // The host-owned alias of the agent whose turn runs this tool. Without
        // it a guest `dispatch` call reports no caller, which the wake backend
        // records as "no agent turn behind this call" — omission narrows
        // attribution, it never widens it.
        .map(|tool| match caller_alias {
            Some(alias) => tool.with_caller_alias(alias),
            None => tool,
        });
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
                tool_arcs.push(Arc::new(tool));
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zeroclaw_config::schema::{
        ApprovalGroupConfig, ApprovalPolicyConfig, BrowserConfig, Config, FileDownloadConfig,
        MemoryConfig, SopApprovalConfig,
    };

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
        use std::os::unix::fs::PermissionsExt;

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
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&hook, permissions).unwrap();

        let filter_marker = tmp.path().join("host-filter-ran");
        let filter = tmp.path().join("clean-filter");
        std::fs::write(
            &filter,
            format!("#!/bin/sh\ntouch {}\ncat\n", filter_marker.display()),
        )
        .unwrap();
        let mut filter_permissions = std::fs::metadata(&filter).unwrap().permissions();
        filter_permissions.set_mode(0o755);
        std::fs::set_permissions(&filter, filter_permissions).unwrap();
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
        use zeroclaw_tools::tool_search::ToolAccessPolicy;
        let registry = std::sync::Arc::new(McpRegistry::connect_all(&[]).await.unwrap());

        // No policy → both tools present.
        let both = build_mcp_capability_tools(&registry, None);
        let names: Vec<_> = both.iter().map(|t| t.name().to_string()).collect();
        assert!(names.contains(&"mcp_resources".to_string()));
        assert!(names.contains(&"mcp_prompts".to_string()));

        // Deny mcp_prompts → only mcp_resources present.
        let policy =
            ToolAccessPolicy::from_security(None, Some(&["mcp_prompts".to_string()]), None);
        let one = build_mcp_capability_tools(&registry, policy.as_ref());
        let names: Vec<_> = one.iter().map(|t| t.name().to_string()).collect();
        assert!(names.contains(&"mcp_resources".to_string()));
        assert!(!names.contains(&"mcp_prompts".to_string()));
    }

    /// The capability tools register during assembly, after plugin tools, so
    /// their names are reserved up front for the plugin loader.
    #[tokio::test]
    async fn mcp_capability_tool_names_are_reserved_before_plugins_load() {
        let registry = std::sync::Arc::new(McpRegistry::connect_all(&[]).await.unwrap());
        let mut reserved = std::collections::HashSet::new();
        reserve_deferred_host_names(&Config::default(), &mut reserved);

        let built: Vec<String> = build_mcp_capability_tools(&registry, None)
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

    /// The Serply resolver only honours `ZEROCLAW_web_search__serply_api_key`
    /// if the runtime hands it the loader's override state. Pin the mapping for
    /// the three states the loader can produce (no override, non-empty
    /// override, blank override) using the same `set_prop` path the loader
    /// uses, so a schema-mirror value wins for the process while on-disk
    /// rotation stays in force when no override is active.
    #[test]
    #[cfg(feature = "tools-external")]
    fn serply_api_key_override_mirrors_env_override_state() {
        let mut cfg = Config::default();

        // No override: the tool keeps resolving the key from config.toml.
        cfg.web_search.serply_api_key = Some("stored-key".to_string());
        assert_eq!(serply_api_key_override(&cfg), None);

        // `ZEROCLAW_web_search__serply_api_key=env-key` applied by the loader.
        cfg.set_prop("web_search.serply_api_key", "env-key")
            .unwrap();
        cfg.env_overridden_paths
            .insert("web_search.serply_api_key".to_string());
        assert_eq!(
            serply_api_key_override(&cfg),
            Some(Some("env-key".to_string()))
        );

        // A blank override clears the in-memory value but stays overridden, so
        // the tool must report "not configured" rather than read the disk key.
        cfg.set_prop("web_search.serply_api_key", "").unwrap();
        assert_eq!(serply_api_key_override(&cfg), Some(None));
    }

    #[test]
    fn optional_builtin_is_not_constructed_or_exposed_until_selected() {
        let mut selection = zeroclaw_config::builtin_tools::BuiltinToolsConfig {
            optional: Vec::new(),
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
            None,
        )
        .unwrap();
        assert!(!tmp.path().join("optional.db").exists());
        assert!(built.delegate_handle.is_none());
        assert!(built.poll_handle.is_none());
        assert!(built.ask_user_handle.is_none());
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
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

    /// The main registry hands the caller ceiling to the tools that start
    /// another agent's turn or store work for later: `spawn_subagent` and
    /// `send_message_to_peer` take it through an optional builder, and
    /// `cron_update`, `cron_run` and `schedule` through an `Option` parameter,
    /// so the compiler forces neither and a call site that passes `None` still
    /// builds. Passing `None` there lets a bounded chain relay, spawn, or store
    /// a job out of its ceiling. (`cron_add` is pinned end to end by
    /// `bounded_delegate_cron_job_inherits_ceiling`.) Pinned by identity (the
    /// very handle the caller supplied), with the no-ceiling registry as the
    /// control that shows the accessor reads the tool's own field.
    #[test]
    fn main_registry_hands_its_caller_ceiling_to_every_tool_that_carries_one() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp);
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let mem: Arc<dyn Memory> = Arc::from(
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
        let risk = zeroclaw_config::schema::RiskProfileConfig::default();

        let build = |ceiling: Option<caller_ceiling::CallerCeiling>| {
            all_tools_with_runtime(
                Arc::new(cfg.clone()),
                &security,
                &risk,
                "test-agent",
                Arc::new(NativeRuntime::new()),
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
                None,
                None,
                None,
                ceiling,
            )
            .expect("production registry must build")
            .unfiltered_tool_arcs
        };
        let ceiling_of = |tools: &[Arc<dyn Tool>], name: &str| {
            let tool = tools
                .iter()
                .find(|tool| tool.name() == name)
                .unwrap_or_else(|| panic!("the main registry must install `{name}`"));
            let any = tool
                .as_any()
                .unwrap_or_else(|| panic!("`{name}` must be inspectable in a test build"));
            match name {
                "spawn_subagent" => any
                    .downcast_ref::<SpawnSubagentTool>()
                    .expect("spawn_subagent downcasts")
                    .caller_ceiling_for_test()
                    .cloned(),
                "send_message_to_peer" => any
                    .downcast_ref::<SendMessageToPeerTool>()
                    .expect("send_message_to_peer downcasts")
                    .caller_ceiling_for_test()
                    .cloned(),
                "cron_update" => any
                    .downcast_ref::<CronUpdateTool>()
                    .expect("cron_update downcasts")
                    .caller_ceiling_for_test()
                    .cloned(),
                "cron_run" => any
                    .downcast_ref::<CronRunTool>()
                    .expect("cron_run downcasts")
                    .caller_ceiling_for_test()
                    .cloned(),
                "schedule" => any
                    .downcast_ref::<ScheduleTool>()
                    .expect("schedule downcasts")
                    .caller_ceiling_for_test()
                    .cloned(),
                other => panic!("no ceiling accessor for `{other}`"),
            }
        };

        let ceiling: caller_ceiling::CallerCeiling = Arc::new(std::sync::OnceLock::new());
        let with_ceiling = build(Some(Arc::clone(&ceiling)));
        let without_ceiling = build(None);
        for name in [
            "spawn_subagent",
            "send_message_to_peer",
            "cron_update",
            "cron_run",
            "schedule",
        ] {
            let carried = ceiling_of(&with_ceiling, name)
                .unwrap_or_else(|| panic!("`{name}` was built without the caller ceiling"));
            assert!(
                Arc::ptr_eq(&carried, &ceiling),
                "`{name}` must carry the very ceiling the registry was given"
            );
            assert!(
                ceiling_of(&without_ceiling, name).is_none(),
                "control: with no ceiling given, `{name}` carries none"
            );
        }
    }

    fn test_config(tmp: &TempDir) -> Config {
        Config {
            tools: zeroclaw_config::builtin_tools::BuiltinToolsConfig {
                optional: vec!["*".into()],
            },
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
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
                // No caller ceiling: this registry is not bounded by a caller.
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
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let shell = tmp.path().join("all-tools-configured-shell");
        std::fs::write(&shell, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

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
        let ca = params.self_signed(&ca_key).unwrap();
        let client = |name: &str| {
            let key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(vec![name.into()]).unwrap();
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
            let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
            (cert, key)
        };
        let (cert_a, key_a) = client("identity-a");
        let (cert_b, key_b) = client("identity-b");
        let server_key = rcgen::KeyPair::generate().unwrap();
        let server_cert =
            rcgen::CertificateParams::new(vec!["a.example".into(), "b.example".into()])
                .unwrap()
                .signed_by(&server_key, &ca, &ca_key)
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

    /// A skill package ships a directory, not a component, so the skill loader
    /// below returns real `Skill` values rather than a construction witness.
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

    /// Peripheral and skill tools register during assembly, after plugin
    /// tools, so the loader cannot reserve their names. Assembly does: a guest
    /// that declares a connected peripheral's tool name, or a skill tool's name
    /// shortened past its `__` separator, is refused there and the host tool
    /// keeps the name. The guest with an ordinary name is the control.
    #[cfg(feature = "plugins-wasm-cranelift")]
    #[tokio::test]
    async fn colliding_plugin_tools_taking_late_host_tool_names_are_refused_in_assembly() {
        use crate::tools::scoped::{ScopedAssembly, ScopedToolRegistry};

        let skill_name = "release-notes-assistant-for-the-quarterly-plugin-review-board";
        let skill_tool_name = skill_tool::composed_tool_name(skill_name, "invoke");
        assert!(
            !skill_tool_name.contains(zeroclaw_tools::mcp_client::MCP_TOOL_NAME_SEPARATOR),
            "the shortened skill tool name falls outside the MCP separator rule: \
             {skill_tool_name}"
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
        // The peripheral factory is process-wide; the shared trap builds a tool
        // named after this test's board.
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
            None,
        )
        .unwrap();
        let is_guest = |tool: &dyn Tool| {
            matches!(
                tool.role(),
                zeroclaw_api::attribution::Role::Tool(
                    zeroclaw_api::attribution::ToolKind::WasmPlugin
                )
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

        let skill = crate::skills::Skill {
            name: skill_name.into(),
            description: "Drafts release notes".into(),
            description_localizations: Default::default(),
            version: "0.1.0".into(),
            author: None,
            tags: Vec::new(),
            tools: vec![crate::skills::SkillTool {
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

        // For each late name, whether each registered owner is a guest.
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
            "each late name has exactly one owner, the host tool, not the guest \
             that declared it"
        );
        assert!(
            assembled
                .registry
                .iter()
                .any(|tool| tool.name() == "config-echo" && is_guest(tool.as_ref())),
            "a guest with an unrelated name still registers"
        );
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
        let cfg = test_config(&tmp);

        let tools = all_tools_with_runtime(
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
            None,
        )
        .expect("tool registry builds")
        .tools;

        let send_via = tools
            .iter()
            .find(|t| t.name() == "send_via")
            .expect("send_via is always registered");
        let triggers = send_via.invocation_triggers();
        assert!(
            triggers.iter().any(|t| t == "send this to"),
            "boxed send_via must keep its static triggers; got {triggers:?}"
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
            Some(engine),
            None,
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

    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    struct CapturingRuntime {
        seen_command: Arc<Mutex<Option<String>>>,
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
            let seen_command = Arc::new(Mutex::new(None));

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
        cfg.runtime.docker.mount_workspace = false;
        cfg.claude_code.enabled = true;
        cfg.codex_cli.enabled = true;
        cfg.opencode_cli.enabled = true;
        let risk = zeroclaw_config::schema::RiskProfileConfig {
            sandbox_enabled: Some(false),
            sandbox_backend: Some("none".to_string()),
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
            None,
        )
        .expect("tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();

        for tool_name in ["claude_code", "codex_cli", "opencode_cli"] {
            assert!(
                !names.contains(&tool_name),
                "{tool_name} must not register without runtime filesystem access"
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
            Some(engine),
            None,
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

    /// Every registry the factory builds under a ceiling must hand out
    /// `sop_execute` and `sop_advance` that carry it: a restricted `run` (and
    /// with it a `spawn_subagent` child or a cron-fired job) and a peer relay
    /// come through here, and each of them would otherwise get the instance
    /// whose parked run resumes outside the ceiling. A SOP step turn is not
    /// one of them: it excludes both tools by name. Under a ceiling `sop_execute`
    /// also records no initiating agent, as in the bounded rebuild. Both
    /// construction branches (with and without an audit logger) are exercised.
    #[test]
    fn sop_execute_and_advance_built_under_a_caller_ceiling_carry_it() {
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
        let engine = Arc::new(Mutex::new(SopEngine::new(
            zeroclaw_config::schema::SopConfig::default(),
        )));

        for with_audit in [true, false] {
            for ceiling in [
                None,
                Some(Arc::new(std::sync::OnceLock::from(vec![
                    "sop_execute".to_string(),
                ]))),
            ] {
                let expect = ceiling.is_some();
                let audit =
                    with_audit.then(|| Arc::new(crate::sop::SopAuditLogger::new(Arc::clone(&mem))));
                let tools = all_tools_with_runtime(
                    Arc::new(Config::default()),
                    &security,
                    &zeroclaw_config::schema::RiskProfileConfig::default(),
                    "test-agent",
                    Arc::new(NativeRuntime::new()),
                    Arc::clone(&mem),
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
                    Some(Arc::clone(&engine)),
                    audit,
                    None,
                    ceiling,
                )
                .expect("tool registry builds")
                // The raw instances: the boxed registry wraps each tool in a
                // delegating shell that does not forward `as_any`.
                .unfiltered_tool_arcs;
                let execute = tools
                    .iter()
                    .find(|t| t.name() == "sop_execute")
                    .and_then(|t| t.as_any())
                    .and_then(|any| any.downcast_ref::<SopExecuteTool>())
                    .expect("sop_execute registers and exposes its type");
                let advance = tools
                    .iter()
                    .find(|t| t.name() == "sop_advance")
                    .and_then(|t| t.as_any())
                    .and_then(|any| any.downcast_ref::<SopAdvanceTool>())
                    .expect("sop_advance registers and exposes its type");
                assert_eq!(
                    execute.has_caller_ceiling(),
                    expect,
                    "sop_execute (audit: {with_audit}, ceiling: {expect})"
                );
                assert_eq!(
                    advance.has_caller_ceiling(),
                    expect,
                    "sop_advance (audit: {with_audit}, ceiling: {expect})"
                );
                assert_eq!(
                    execute.has_initiator(),
                    !expect,
                    "sop_execute initiator (audit: {with_audit}, ceiling: {expect})"
                );
            }
        }
    }

    /// The registry factory is where a ceiling enters a turn that is not a
    /// bounded delegate (a restricted run, a SOP step, a cron-fired job), so
    /// `sop_workshop` must pick it up there too, not only through the bounded
    /// delegate rebuild.
    #[tokio::test]
    async fn sop_workshop_built_under_a_caller_ceiling_refuses_persisting_actions() {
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
            zeroclaw_config::schema::SopConfig {
                sops_dir: Some(tmp.path().join("sops").display().to_string()),
                ..zeroclaw_config::schema::SopConfig::default()
            },
        )));

        let propose = serde_json::json!({
            "action": "propose",
            "sop_name": "left-behind",
            "description": "d",
            "procedure_markdown": "## Steps\n\n1. **Check** - Do it.\n",
        });
        let mut outcomes = Vec::new();
        for ceiling in [
            None,
            Some(Arc::new(std::sync::OnceLock::from(vec![
                "sop_workshop".to_string(),
            ]))),
        ] {
            let tools = all_tools_with_runtime(
                Arc::new(Config::default()),
                &security,
                &zeroclaw_config::schema::RiskProfileConfig::default(),
                "test-agent",
                Arc::new(NativeRuntime::new()),
                Arc::clone(&mem),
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
                Some(Arc::clone(&engine)),
                None,
                None,
                ceiling,
            )
            .expect("tool registry builds")
            .tools;
            let workshop = tools
                .iter()
                .find(|t| t.name() == "sop_workshop")
                .expect("sop_workshop registers when procedural memory is enabled");
            outcomes.push(workshop.execute(propose.clone()).await.unwrap());
        }

        // Control first: with no ceiling the same call stores a proposal, so the
        // refusal below is the ceiling and not a broken fixture.
        assert!(outcomes[0].success, "no ceiling: {:?}", outcomes[0].error);
        assert!(!outcomes[1].success);
        assert!(
            outcomes[1]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("not available under a caller tool ceiling")),
            "built under a ceiling, got {:?}",
            outcomes[1].error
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
            Arc::new(Config::default()),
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
            Some(shared_engine.clone()),
            Some(shared_audit.clone()),
            None,
            None,
        )
        .expect("first tool registry builds");
        let session_b = all_tools_with_runtime(
            Arc::new(Config::default()),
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
            Some(shared_engine.clone()),
            Some(shared_audit.clone()),
            None,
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
                Arc::new(Config::default()),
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
                Some(shared_engine.clone()),
                None,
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

    /// `FILESYSTEM_TOOL_NAMES` drives which tools a Bounded delegate rebuilds against
    /// the target's own `SecurityPolicy` (see delegate.rs). If it drifts from what
    /// `default_tools_with_runtime`/`image_info_tool` actually construct,
    /// that rebuild silently misses a filesystem-boundary tool - exactly the class of
    /// bug this constant exists to prevent. Keep it in lockstep with the constructors.
    #[test]
    fn filesystem_tool_names_match_constructed_tools() {
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            ..SecurityPolicy::default()
        });
        let runtime: Arc<dyn RuntimeAdapter> = Arc::new(NativeRuntime::new());

        let mut tools = default_tools_with_runtime(security.clone(), runtime);
        tools.push(image_info_tool(security));

        let constructed: std::collections::BTreeSet<&str> =
            tools.iter().map(|t| t.name()).collect();
        let declared: std::collections::BTreeSet<&str> =
            FILESYSTEM_TOOL_NAMES.iter().copied().collect();

        assert_eq!(
            constructed, declared,
            "FILESYSTEM_TOOL_NAMES is out of sync with the constructed filesystem-boundary \
             tools — update the constant (or the constructors) so a Bounded delegate rebuild \
             cannot silently miss one"
        );
    }

    /// Companion to `filesystem_tool_names_match_constructed_tools`: proves
    /// `WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT` doesn't reference a typo or
    /// a tool that no longer exists, using the SAME full-registry factory
    /// production uses, with every optional feature that gates one of these
    /// tools turned on.
    #[cfg(all(
        feature = "tools-external",
        feature = "tool-linkedin",
        feature = "tool-claude-code",
        feature = "tool-claude-code-runner",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli",
        feature = "tool-notion",
        feature = "tool-jira",
        feature = "tool-composio",
        feature = "tool-google-workspace",
        feature = "tool-microsoft365",
        feature = "tool-project-intel"
    ))]
    #[test]
    fn workspace_bound_tool_names_beyond_default_are_actually_constructed() {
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
        let browser = BrowserConfig {
            enabled: true,
            // See `maximal_tool_registry`'s identical field: `browser_tool`
            // gates full automation on this flag alone, and this test's job
            // is specifically to prove every name in
            // `WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT` gets constructed
            // with every relevant feature enabled.
            automation_enabled: true,
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let mut cfg = test_config(&tmp);
        cfg.data_retention.enabled = true;
        cfg.linkedin.enabled = true;
        cfg.image_gen.enabled = true;
        cfg.claude_code.enabled = true;
        cfg.claude_code_runner.enabled = true;
        cfg.codex_cli.enabled = true;
        cfg.opencode_cli.enabled = true;
        cfg.file_upload.url = Some("https://example.com/upload".into());
        cfg.file_upload_bundle.url = Some("https://example.com/upload-bundle".into());
        cfg.file_download.url = Some("https://example.com/download".into());

        let tools = all_tools_with_runtime(
            Arc::new(cfg.clone()),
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
            None,
        )
        .expect("tool registry builds")
        .tools;

        let constructed: std::collections::BTreeSet<&str> =
            tools.iter().map(|t| t.name()).collect();
        for name in WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT {
            assert!(
                constructed.contains(name),
                "'{name}' listed in WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT was not \
                 constructed by all_tools_with_runtime with every relevant feature \
                 enabled - the name is stale or its enabling config flag changed"
            );
        }
    }

    /// Every bounded-delegation category, paired with its name for diagnostics.
    fn bounded_classification_lists() -> [(&'static str, &'static [&'static str]); 9] {
        [
            ("MEMORY_TOOL_NAMES", zeroclaw_tools::MEMORY_TOOL_NAMES),
            ("FILESYSTEM_TOOL_NAMES", FILESYSTEM_TOOL_NAMES),
            (
                "WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT",
                WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT,
            ),
            ("IDENTITY_BOUND_TOOL_NAMES", IDENTITY_BOUND_TOOL_NAMES),
            ("AUTONOMY_REBOUND_TOOL_NAMES", AUTONOMY_REBOUND_TOOL_NAMES),
            ("CHANNEL_REBOUND_TOOL_NAMES", CHANNEL_REBOUND_TOOL_NAMES),
            ("SAFE_FOR_BOUNDED_REUSE", SAFE_FOR_BOUNDED_REUSE),
            (
                "REBOUND_BY_DOWNCAST_TOOL_NAMES",
                REBOUND_BY_DOWNCAST_TOOL_NAMES,
            ),
            ("BOUNDED_DENIED_TOOL_NAMES", BOUNDED_DENIED_TOOL_NAMES),
        ]
    }

    /// Classified names that are built OUTSIDE `all_tools_with_runtime`, so the
    /// maximal registry never contains them.
    const BUILT_OUTSIDE_THE_FACTORY: [&str; 2] = [
        // `build_mcp_capability_tools`, registered by the assembly seam.
        "mcp_resources",
        "mcp_prompts",
    ];

    /// Builds a registry with every config-gated integration switched on, so the
    /// inventory the completeness test walks is the widest one the production
    /// factory can produce.
    ///
    /// A default config hides most of these behind their `enabled` flag, which is
    /// exactly how a name can stay unclassified while a sync test reports green.
    fn maximal_tool_registry(tmp: &TempDir) -> Vec<String> {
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

        let mut cfg = test_config(tmp);
        cfg.skills.prompt_injection_mode =
            zeroclaw_config::schema::SkillsPromptInjectionMode::Compact;

        // Per-agent resolution: `llm_task` needs the agent to resolve a provider.
        cfg.providers.models.custom.insert(
            "completeness".to_string(),
            zeroclaw_config::schema::CustomModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    model: Some("test-model".to_string()),
                    api_key: Some("sk-test".to_string()),
                    ..Default::default()
                },
            },
        );
        cfg.agents.insert(
            "test-agent".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "custom.completeness".into(),
                ..zeroclaw_config::schema::AliasedAgentConfig::default()
            },
        );

        // Config-gated integrations, with dummy credentials.
        cfg.notion.enabled = true;
        cfg.notion.api_key = "dummy-notion-key".to_string();
        cfg.jira.enabled = true;
        cfg.jira.base_url = "https://example.invalid".to_string();
        cfg.jira.api_token = "dummy-jira-token".to_string();
        cfg.google_workspace.enabled = true;
        cfg.composio.enabled = true;
        cfg.composio.api_key = Some("dummy-composio-key".to_string());
        cfg.text_browser.enabled = true;
        cfg.browser_delegate.enabled = true;
        cfg.project_intel.enabled = true;
        cfg.security_ops.enabled = true;
        cfg.cloud_ops.enabled = true;
        cfg.a2a.client.enabled = true;
        cfg.knowledge.enabled = true;
        cfg.knowledge.db_path = tmp
            .path()
            .join("knowledge.db")
            .to_string_lossy()
            .to_string();
        cfg.sop.procedural_memory_enabled = true;
        cfg.data_retention.enabled = true;
        cfg.linkedin.enabled = true;
        cfg.image_gen.enabled = true;
        cfg.file_upload.url = Some("https://example.invalid/upload".to_string());
        cfg.file_download.url = Some("https://example.invalid/download".to_string());
        cfg.file_upload_bundle.url = Some("https://example.invalid/bundle".to_string());
        cfg.claude_code_runner.enabled = true;
        // Coding CLIs are gated on config AND on the runtime granting shell +
        // filesystem access, which `NativeRuntime` does.
        cfg.claude_code.enabled = true;
        cfg.codex_cli.enabled = true;
        cfg.opencode_cli.enabled = true;
        // Graph needs a tenant and a client to register at all.
        cfg.microsoft365.enabled = true;
        cfg.microsoft365.tenant_id = Some("dummy-tenant".to_string());
        cfg.microsoft365.client_id = Some("dummy-client".to_string());
        // The default auth_flow is `client_credentials`, which fails FAST without
        // a secret - and that fail-fast returns from `all_tools_with_runtime`
        // entirely, truncating the inventory. Without this line the test silently
        // walks a registry that stops at microsoft365.
        cfg.microsoft365.client_secret = Some("dummy-secret".to_string());
        // `TokenCache::new` refuses to run while token_cache_encrypted is set,
        // because that encryption is not implemented yet - and that refusal
        // makes the tool skip registration.
        cfg.microsoft365.token_cache_encrypted = false;
        // `discord_search` is registered when some Discord alias archives.
        cfg.channels.discord.insert(
            "completeness".to_string(),
            zeroclaw_config::schema::DiscordConfig {
                archive: true,
                ..Default::default()
            },
        );
        // `email_search`/`email_read` need at least one enabled email channel.
        cfg.channels.email.insert(
            "completeness".to_string(),
            zeroclaw_config::scattered_types::EmailConfig {
                enabled: true,
                ..Default::default()
            },
        );

        let browser = BrowserConfig {
            enabled: true,
            // `browser_tool`'s factory gates full automation on this flag
            // alone (separate from `enabled`) — this fixture's job is to
            // enable every feature so every constructible tool actually
            // gets constructed, so it needs both.
            automation_enabled: true,
            ..BrowserConfig::default()
        };
        let http = zeroclaw_config::schema::HttpRequestConfig {
            enabled: true,
            ..Default::default()
        };
        let web_fetch = zeroclaw_config::schema::WebFetchConfig {
            enabled: true,
            ..Default::default()
        };

        let sop_engine = Arc::new(Mutex::new(SopEngine::new(
            zeroclaw_config::schema::SopConfig::default(),
        )));

        let built = all_tools_with_runtime(
            Arc::new(cfg.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "test-agent",
            Arc::new(NativeRuntime::new()),
            mem,
            Some("dummy-composio-key"),
            Some("default"),
            &browser,
            &http,
            &web_fetch,
            tmp.path(),
            &cfg.agents.clone(),
            None,
            &cfg,
            None,
            false,
            None,
            Some(sop_engine),
            None,
            None,
            None,
        )
        .expect("tool registry builds");
        built
            .tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect()
    }

    /// Replaces the three hand-maintained sync tests with a real completeness
    /// check: every tool the production factory builds must fall in EXACTLY one
    /// bounded-delegation category.
    ///
    /// The three tests this supersedes only asked whether the names already in a
    /// list get constructed. That is circular - it cannot see a name nobody
    /// added, which is precisely how three identity-bound cron tools arrived
    /// upstream and sat unclassified while all three reported green.
    ///
    /// Note what this test is and is not for. The SECURITY guarantee is the
    /// deny-by-default fallback: an unclassified name is omitted, never
    /// inherited. This test protects against the other failure - silent LOSS of
    /// function - and forces a deliberate decision for each new tool.
    ///
    /// It walks a STATIC inventory, so it says nothing about MCP tools, whose
    /// names exist only at runtime. Those are asserted where they actually get
    /// decided, at the fallback itself, by
    /// `bounded_cross_profile_admits_only_target_granted_mcp_servers`: a
    /// synthetic `<server>__<tool>` from a server the target was not granted is
    /// omitted, while one from a granted server survives. Checking MCP here
    /// instead would reproduce the blind spot that let `send_via` through.
    ///
    /// Confirmed non-circular by removing `cron_run`/`cron_list`/`cron_runs`
    /// from `IDENTITY_BOUND_TOOL_NAMES` and re-running: this test names all
    /// three, while the three sync tests it complements stay green - which is
    /// the exact scenario that let them arrive unclassified in the first place.
    #[cfg(all(
        feature = "tools-external",
        feature = "tool-linkedin",
        feature = "tool-claude-code",
        feature = "tool-claude-code-runner",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli",
        feature = "tool-notion",
        feature = "tool-jira",
        feature = "tool-composio",
        feature = "tool-google-workspace",
        feature = "tool-microsoft365",
        feature = "tool-project-intel"
    ))]
    #[test]
    fn every_constructed_tool_is_classified_for_bounded_delegation() {
        let tmp = TempDir::new().unwrap();
        let constructed = maximal_tool_registry(&tmp);

        // A floor, so a config that quietly stops enabling integrations cannot
        // turn this into a green no-op over a handful of tools.
        assert!(
            constructed.len() >= 60,
            "the maximal registry should be far larger than this; only {} tools were \
             built, so the fixture has stopped enabling integrations and this test is \
             no longer checking what it claims: {constructed:?}",
            constructed.len()
        );

        let lists = bounded_classification_lists();
        let mut unclassified: Vec<&str> = Vec::new();
        let mut duplicated: Vec<String> = Vec::new();

        for name in &constructed {
            // `delegate` is the one name that never reaches a target: the bounded
            // filter strips it to prevent recursion.
            if name == crate::tools::delegate::DelegateTool::NAME {
                continue;
            }
            let hits: Vec<&str> = lists
                .iter()
                .filter(|(_, list)| list.contains(&name.as_str()))
                .map(|(list_name, _)| *list_name)
                .collect();
            match hits.len() {
                0 => unclassified.push(name),
                1 => {}
                _ => duplicated.push(format!("{name} in {hits:?}")),
            }
        }

        assert!(
            unclassified.is_empty(),
            "these tools are constructed by all_tools_with_runtime but belong to no \
             bounded-delegation category. The fallback denies them, so they are SAFE \
             but silently unavailable to every bounded target. Classify each one \
             (rebuilt / safe to reuse / denied) rather than leaving it to the \
             fallback: {unclassified:?}"
        );
        assert!(
            duplicated.is_empty(),
            "these tools are in more than one category, so which one wins depends on \
             the order the fallback happens to check: {duplicated:?}"
        );

        // The other direction: a classified name that nothing builds is a typo or
        // a tool that was deleted, and the fallback would never consult it. The
        // exceptions are the names built OUTSIDE `all_tools_with_runtime`, which
        // is the very reason they went unnoticed long enough to need classifying.
        let built_elsewhere = BUILT_OUTSIDE_THE_FACTORY;
        let mut stale: Vec<String> = Vec::new();
        for (list_name, list) in lists {
            for name in list {
                if built_elsewhere.contains(name) {
                    continue;
                }
                if !constructed.iter().any(|built| built == name) {
                    stale.push(format!("{name} ({list_name})"));
                }
            }
        }
        assert!(
            stale.is_empty(),
            "these names are classified but nothing in the maximal registry builds \
             them - either a typo, or a tool that no longer exists. A name here is \
             dead weight the fallback will never match: {stale:?}"
        );
    }

    /// Same completeness check as `every_constructed_tool_is_classified_for_bounded_delegation`,
    /// but valid in ANY feature set, so the default build and the all-features
    /// build are each held to it (the strict version above only exists when
    /// every opt-in feature is on).
    ///
    /// What differs between feature sets is only which `cfg(feature)` branch of
    /// `all_tools_with_runtime` registers a tool; the `cfg(not(feature))` branch
    /// registers nothing. The classification lists are not feature-gated, so the
    /// invariant is: a tool the build can construct is in exactly one category,
    /// a tool whose compilation group is absent is never constructed, and a
    /// classified inventory name whose group IS compiled is actually built.
    #[test]
    fn constructed_tools_are_classified_in_this_feature_set() {
        let tmp = TempDir::new().unwrap();
        let constructed = maximal_tool_registry(&tmp);
        let inventory = zeroclaw_tools::inventory::BUILTIN_TOOLS;

        let compiled_rows = inventory.iter().filter(|spec| spec.compiled()).count();
        assert!(
            constructed.len() * 2 >= compiled_rows,
            "the maximal registry built {} tools for {compiled_rows} compiled inventory \
             rows; the fixture has stopped enabling integrations and this test would \
             check almost nothing: {constructed:?}",
            constructed.len()
        );

        let compiled_out_but_built: Vec<&str> = inventory
            .iter()
            .filter(|spec| !spec.compiled())
            .filter(|spec| constructed.iter().any(|built| built == spec.name))
            .map(|spec| spec.name)
            .collect();
        assert!(
            compiled_out_but_built.is_empty(),
            "these tools are built although their compilation group is absent from \
             this build: {compiled_out_but_built:?}"
        );

        let lists = bounded_classification_lists();
        let mut unclassified: Vec<&str> = Vec::new();
        let mut duplicated: Vec<String> = Vec::new();
        for name in &constructed {
            if name == crate::tools::delegate::DelegateTool::NAME {
                continue;
            }
            let hits: Vec<&str> = lists
                .iter()
                .filter(|(_, list)| list.contains(&name.as_str()))
                .map(|(list_name, _)| *list_name)
                .collect();
            match hits.len() {
                0 => unclassified.push(name),
                1 => {}
                _ => duplicated.push(format!("{name} in {hits:?}")),
            }
        }
        assert!(
            unclassified.is_empty(),
            "built in this feature set but in no bounded-delegation category: {unclassified:?}"
        );
        assert!(
            duplicated.is_empty(),
            "built in this feature set but in more than one category: {duplicated:?}"
        );

        let mut stale: Vec<String> = Vec::new();
        for (list_name, list) in lists {
            for name in list {
                if BUILT_OUTSIDE_THE_FACTORY.contains(name) {
                    continue;
                }
                let compiled_inventory_row = zeroclaw_tools::inventory::builtin_tool(name)
                    .is_some_and(|spec| spec.compiled());
                if compiled_inventory_row && !constructed.iter().any(|built| built == name) {
                    stale.push(format!("{name} ({list_name})"));
                }
            }
        }
        assert!(
            stale.is_empty(),
            "classified, compiled into this build, and yet not built by the maximal \
             registry: {stale:?}"
        );
    }

    /// The feature-gated tests above only exist when every opt-in tool feature
    /// is on, and a build with only some of them compiles them out without a
    /// word. Fail loudly on that partial state instead.
    ///
    /// `tools-compat` (root `Cargo.toml`, run by the "Test (opt-in tools)" CI
    /// job) turns all of them on at once, and a default build turns none on;
    /// those are the two states the suite supports. The second assertion keeps
    /// this list in step with the canonical set so a new opt-in feature cannot
    /// be added without this guard (and the `cfg(all(...))` lists) learning of it.
    #[test]
    fn opt_in_tool_features_are_all_on_or_all_off() {
        let gates: [(&str, bool); 12] = [
            ("tools-external", cfg!(feature = "tools-external")),
            ("tool-linkedin", cfg!(feature = "tool-linkedin")),
            ("tool-claude-code", cfg!(feature = "tool-claude-code")),
            (
                "tool-claude-code-runner",
                cfg!(feature = "tool-claude-code-runner"),
            ),
            ("tool-codex-cli", cfg!(feature = "tool-codex-cli")),
            ("tool-opencode-cli", cfg!(feature = "tool-opencode-cli")),
            ("tool-notion", cfg!(feature = "tool-notion")),
            ("tool-jira", cfg!(feature = "tool-jira")),
            ("tool-composio", cfg!(feature = "tool-composio")),
            (
                "tool-google-workspace",
                cfg!(feature = "tool-google-workspace"),
            ),
            ("tool-microsoft365", cfg!(feature = "tool-microsoft365")),
            ("tool-project-intel", cfg!(feature = "tool-project-intel")),
        ];

        let mut canonical: Vec<&str> = zeroclaw_config::opt_in_tools::OptInTool::ALL
            .iter()
            .map(|tool| tool.feature())
            .collect();
        canonical.push("tools-external");
        canonical.sort_unstable();
        let mut guarded: Vec<&str> = gates.iter().map(|(name, _)| *name).collect();
        guarded.sort_unstable();
        assert_eq!(
            guarded, canonical,
            "the opt-in tool feature set changed: update this guard and the \
             `cfg(all(feature = ...))` lists on the gated tests in this module"
        );

        let on: Vec<&str> = gates
            .iter()
            .filter(|(_, on)| *on)
            .map(|(n, _)| *n)
            .collect();
        let off: Vec<&str> = gates
            .iter()
            .filter(|(_, on)| !*on)
            .map(|(n, _)| *n)
            .collect();
        assert!(
            on.is_empty() || off.is_empty(),
            "only some opt-in tool features are enabled, so the tests gated on all of \
             them were compiled out without running. enabled: {on:?}; missing: {off:?}. \
             Enable all of them (the root crate's `tools-compat`) or none."
        );
    }
    /// The categories must cover the compiled inventory
    /// (`zeroclaw_tools::inventory::BUILTIN_TOOLS`), not only whatever
    /// `maximal_tool_registry` happens to build: a tool whose gate that fixture
    /// forgets to switch on would otherwise stay unclassified while the
    /// completeness test above reports green, which is how the `a2a_*` tools
    /// went unclassified. Every inventoried name must be in exactly one list,
    /// except the few below that never reach the classifier.
    #[test]
    fn every_inventoried_tool_is_classified_for_bounded_delegation() {
        let never_reaches_the_classifier = [
            (
                "delegate",
                "the bounded filter strips the caller's own instance itself",
            ),
            (
                "execute_pipeline",
                "minted by the scoped assembly from the config it is given; the bounded \
                 assembly runs with `Config::default()`, so it is never in the registry",
            ),
            (
                "tool_search",
                "minted by the scoped assembly behind deferred MCP loading, which the \
                 bounded assembly leaves off (`connect_mcp: false`, no MCP registry)",
            ),
        ];
        for (name, reason) in never_reaches_the_classifier {
            assert!(
                zeroclaw_tools::inventory::is_builtin_tool_name(name),
                "`{name}` is exempted ({reason}) but is not in BUILTIN_TOOLS - stale exemption"
            );
        }

        let inventory = zeroclaw_tools::inventory::BUILTIN_TOOLS;
        assert!(
            inventory.len() >= 60,
            "the inventory should be far larger than this; only {} rows",
            inventory.len()
        );

        let lists = bounded_classification_lists();
        let mut unclassified: Vec<&str> = Vec::new();
        let mut duplicated: Vec<String> = Vec::new();
        for spec in inventory {
            if never_reaches_the_classifier
                .iter()
                .any(|(name, _)| *name == spec.name)
            {
                continue;
            }
            let hits: Vec<&str> = lists
                .iter()
                .filter(|(_, list)| list.contains(&spec.name))
                .map(|(list_name, _)| *list_name)
                .collect();
            match hits.len() {
                0 => unclassified.push(spec.name),
                1 => {}
                _ => duplicated.push(format!("{} in {hits:?}", spec.name)),
            }
        }
        assert!(
            unclassified.is_empty(),
            "these inventoried tools belong to no bounded-delegation category; classify \
             each one (rebuilt / safe to reuse / rebound / denied): {unclassified:?}"
        );
        assert!(
            duplicated.is_empty(),
            "these inventoried tools are in more than one category: {duplicated:?}"
        );
    }

    /// A name cannot be both denied and reusable. Without this, moving one of
    /// the denied names into `SAFE_FOR_BOUNDED_REUSE` would silently win - the
    /// fallback checks the safe list and never consults the denial list.
    #[test]
    fn denied_bounded_tool_names_are_disjoint_from_every_reuse_and_rebuild_list() {
        for denied in BOUNDED_DENIED_TOOL_NAMES {
            assert!(
                !SAFE_FOR_BOUNDED_REUSE.contains(denied),
                "'{denied}' is listed as denied for bounded targets and as safe to \
                 reuse; the safe list wins at runtime, so this is a real conflict"
            );
            assert!(
                !REBOUND_BY_DOWNCAST_TOOL_NAMES.contains(denied),
                "'{denied}' is listed as denied for bounded targets and as rebound \
                 by downcast, which would hand the target a rebound instance"
            );
            for (list_name, list) in [
                ("FILESYSTEM_TOOL_NAMES", FILESYSTEM_TOOL_NAMES),
                (
                    "WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT",
                    WORKSPACE_BOUND_TOOL_NAMES_BEYOND_DEFAULT,
                ),
                ("IDENTITY_BOUND_TOOL_NAMES", IDENTITY_BOUND_TOOL_NAMES),
                ("AUTONOMY_REBOUND_TOOL_NAMES", AUTONOMY_REBOUND_TOOL_NAMES),
                ("CHANNEL_REBOUND_TOOL_NAMES", CHANNEL_REBOUND_TOOL_NAMES),
            ] {
                assert!(
                    !list.contains(denied),
                    "'{denied}' is listed as denied for bounded targets and also in \
                     {list_name}, which would rebuild it for the target instead"
                );
            }
        }
    }

    /// Proves `IDENTITY_BOUND_TOOL_NAMES` doesn't reference a typo or a tool
    /// that no longer exists, using the SAME full-registry factory
    /// production uses, with every optional gate that hides one of these
    /// tools (currently only `read_skill`'s Compact skills-prompt mode)
    /// turned on. Same principle as
    /// `workspace_bound_tool_names_beyond_default_are_actually_constructed`
    /// above, for the `agent_alias`-capture class instead of the
    /// `workspace_dir`/`SecurityPolicy`-capture class.
    #[test]
    fn identity_bound_tool_names_are_actually_constructed() {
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
        let browser = BrowserConfig::default();
        let http = zeroclaw_config::schema::HttpRequestConfig::default();
        let mut cfg = test_config(&tmp);
        cfg.skills.prompt_injection_mode =
            zeroclaw_config::schema::SkillsPromptInjectionMode::Compact;
        // Two members of this list are config-gated, so a default config would
        // let the loop below pass while never constructing them:
        // `llm_task` needs the agent to resolve a model provider, and
        // `sop_approve` needs a SOP engine handle. The assertion claims "with
        // every relevant feature enabled" - this is what makes that true.
        cfg.providers.models.custom.insert(
            "sync-test".to_string(),
            zeroclaw_config::schema::CustomModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    model: Some("test-model".to_string()),
                    ..Default::default()
                },
            },
        );
        cfg.agents.insert(
            "test-agent".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "custom.sync-test".into(),
                ..zeroclaw_config::schema::AliasedAgentConfig::default()
            },
        );
        let sop_engine = Arc::new(Mutex::new(SopEngine::new(
            zeroclaw_config::schema::SopConfig::default(),
        )));

        let tools = all_tools_with_runtime(
            Arc::new(cfg.clone()),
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
            Some(sop_engine),
            None,
            None,
            None,
        )
        .expect("tool registry builds")
        .tools;

        let constructed: std::collections::BTreeSet<&str> =
            tools.iter().map(|t| t.name()).collect();
        for name in IDENTITY_BOUND_TOOL_NAMES {
            assert!(
                constructed.contains(name),
                "'{name}' listed in IDENTITY_BOUND_TOOL_NAMES was not constructed by \
                 all_tools_with_runtime with every relevant feature enabled - the name \
                 is stale or its enabling config flag changed"
            );
        }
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
        assert!(!names.contains(&"browser_open"));
        assert!(!names.contains(&"browser"));
        assert!(names.contains(&"schedule"));
        assert!(names.contains(&"model_routing_config"));
        assert_eq!(
            names.contains(&"pushover"),
            cfg!(feature = "tools-external")
        );
        assert!(names.contains(&"proxy_config"));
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
        assert!(names.contains(&"browser_open"));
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
        .expect("browser automation tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(names.contains(&"browser_open"));
        assert!(names.contains(&"browser"));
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
        .expect("automation-only tool registry builds")
        .tools;
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert!(!names.contains(&"browser_open"));
        assert!(names.contains(&"browser"));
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
                Arc::new(Config::default()),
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
                Some(sop_engine),
                Some(sop_audit),
                None,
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
    fn all_tools_hands_the_forwarded_environment_to_the_delegate_tool() {
        // The registry installs the session's forwarded environment on its own
        // `shell`; the delegate tool must receive the same handle so the shell
        // it rebuilds for a bounded target is given it too.
        let tmp = TempDir::new().unwrap();
        let security = Arc::new(SecurityPolicy::default());
        let mem_cfg = MemoryConfig {
            backend: "markdown".into(),
            ..MemoryConfig::default()
        };
        let build = |tui_env: Option<HashMap<String, String>>| {
            let mem: Arc<dyn Memory> =
                Arc::from(zeroclaw_memory::create_memory(&mem_cfg, tmp.path(), None).unwrap());
            let mut agents = HashMap::new();
            agents.insert(
                "researcher".to_string(),
                AliasedAgentConfig {
                    model_provider: "ollama.researcher".into(),
                    ..Default::default()
                },
            );
            all_tools(
                Arc::new(Config::default()),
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
                &agents,
                Some("delegate-test-credential"),
                &test_config(&tmp),
                None,
                false,
                tui_env,
            )
            .expect("tool registry builds")
        };

        let with_env = build(Some(HashMap::from([(
            "ZC_FORWARDED_ENV_PROBE".to_string(),
            "from-the-session".to_string(),
        )])))
        .delegate_tool
        .expect("the registry builds a delegate tool when agents are configured");
        assert_eq!(
            with_env
                .forwarded_environment()
                .and_then(|env| env.get("ZC_FORWARDED_ENV_PROBE"))
                .map(String::as_str),
            Some("from-the-session"),
            "the delegate tool must carry the session's forwarded environment"
        );

        let without_env = build(None)
            .delegate_tool
            .expect("the registry builds a delegate tool when agents are configured");
        assert!(
            without_env.forwarded_environment().is_none(),
            "control: no forwarded environment in, none carried"
        );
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
        assert!(!names.contains(&"delegate"));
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
        cfg.skills.prompt_injection_mode =
            zeroclaw_config::schema::SkillsPromptInjectionMode::Compact;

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
        // Global stays Full; a runtime profile flips this agent to Compact and
        // the agent selects it via `runtime_profile`.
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
        // Global is Compact; a runtime profile pins this agent to Full and the
        // agent selects it via `runtime_profile`. The Full pin inlines skills
        // eagerly, so read_skill must be omitted.
        cfg.skills.prompt_injection_mode =
            zeroclaw_config::schema::SkillsPromptInjectionMode::Compact;
        cfg.runtime_profiles.insert(
            "full_profile".to_string(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                prompt_injection_mode: Some(
                    zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
                ),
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
            None,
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

    /// Names in the scoped registry assembled with every built-in tool family a
    /// unit test can switch on. The data, config, and workspace directories, the
    /// knowledge database, the security playbook and report directories, the
    /// project report directory, and the plugin directory all point under `tmp`.
    /// Nothing reaches the network: tool construction only records endpoints and
    /// placeholder credentials, and the MCP registry is a test stub whose one
    /// server is never contacted.
    async fn maximal_registry_names(tmp: &TempDir) -> std::collections::BTreeSet<String> {
        use zeroclaw_config::schema::{
            DiscordConfig, McpBundleConfig, McpServerConfig, McpTransport, Microsoft365Config,
            OpenAIModelProviderConfig, SkillsPromptInjectionMode,
        };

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

        let mut cfg = test_config(tmp);
        cfg.tools.optional = vec!["*".into()];
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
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
        cfg.project_intel.report_output_dir =
            tmp.path().join("project-reports").display().to_string();
        cfg.security_ops.enabled = true;
        cfg.security_ops.playbooks_dir = tmp.path().join("playbooks").display().to_string();
        cfg.security_ops.report_output_dir =
            tmp.path().join("security-reports").display().to_string();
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
        let delegate_targets = HashMap::from([(
            "researcher".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.inventory".into(),
                ..Default::default()
            },
        )]);
        let browser = BrowserConfig {
            enabled: true,
            automation_enabled: true,
            allowed_domains: vec!["example.com".into()],
            ..BrowserConfig::default()
        };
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
            Some("inventory-placeholder"),
            None,
            &browser,
            &http,
            &web_fetch,
            &workspace,
            &delegate_targets,
            None,
            &cfg,
            None,
            false,
            None,
            Some(sop_engine),
            Some(sop_audit),
            None,
            // No caller ceiling: this fixture reads the names of the widest
            // registry, which no caller bounds.
            None,
        )
        .expect("tool registry builds");

        // The scoped assembly mints `execute_pipeline` and the MCP capability
        // tools. `acp_delivery` keeps `deliver_file`, which only ACP turns admit.
        let assembled = scoped::ScopedToolRegistry::assemble(scoped::ScopedAssembly {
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

    #[tokio::test]
    async fn every_registered_builtin_is_inventoried() {
        let tmp = TempDir::new().unwrap();
        let registered = maximal_registry_names(&tmp).await;
        assert!(
            registered.contains("shell"),
            "positive control: the maximal registry must be populated; got {registered:?}"
        );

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

    /// What each bounded-ceiling refusal renders to, key by key. These are the exact
    /// English strings the tools returned before they moved into the catalog, so the
    /// move cannot have changed a word the model or an operator reads.
    #[test]
    fn bounded_ceiling_refusals_come_from_the_english_catalog_with_their_wording_pinned() {
        type Message = (
            &'static str,
            &'static [(&'static str, &'static str)],
            &'static str,
        );
        const MESSAGES: &[Message] = &[
            (
                "bounded-ceiling-unsealed",
                &[("tool", "cron_add")],
                "cron_add: refused — this tool was registered under bounded delegation but the \
                 caller's tool ceiling was never sealed, so the job's tool set cannot be bounded",
            ),
            (
                "bounded-ceiling-no-tool-survives",
                &[("tool", "cron_add")],
                "cron_add: refused — no requested tool survives the calling agent's bounded tool \
                 ceiling, and an empty allowed_tools is stored as unrestricted",
            ),
            (
                "bounded-ceiling-deferred-shell",
                &[("tool", "cron_add"), ("shell", "shell")],
                "cron_add: refused — this agent job would keep 'shell', and a deferred agent \
                 later runs it under the owning agent's command policy alone, without the \
                 calling agent's; list the tools the job needs without 'shell'",
            ),
            (
                "bounded-ceiling-job-unrestricted",
                &[("tool", "cron_run")],
                "cron_run: refused — this job stores no allowed_tools, so it would run with the \
                 owning agent's full registry, outside the calling agent's bounded tool ceiling",
            ),
            (
                "bounded-ceiling-job-beyond",
                &[("tool", "cron_run"), ("outside", "file_write, shell")],
                "cron_run: refused — this job's stored allowed_tools reach beyond the calling \
                 agent's bounded tool ceiling (file_write, shell)",
            ),
            (
                "bounded-ceiling-shell-job",
                &[("tool", "schedule")],
                "schedule: refused — this stores or re-arms a shell job, whose command the \
                 scheduler later runs under the owning agent's policy, and 'shell' is outside \
                 the calling agent's bounded tool ceiling",
            ),
            (
                "bounded-ceiling-refused-reason",
                &[("tool", "cron_update"), ("reason", "command not allowed")],
                "cron_update: refused — command not allowed",
            ),
            (
                "bounded-ceiling-sop-workshop-action",
                &[("action", "apply")],
                "sop_workshop `apply` is not available under a caller tool ceiling: it persists \
                 a proposal or SOP definition that runs later, outside that ceiling. `list` and \
                 `inspect` remain available.",
            ),
            (
                "bounded-ceiling-sop-execute-uncancelled",
                &[("sop", "deploy"), ("run", "run-1"), ("error", "store down")],
                "sop_execute: refused — SOP 'deploy' left outside this turn (parked or pending \
                 on a dependency), which a bounded caller's tool ceiling cannot follow past this \
                 turn; run run-1 could NOT be cancelled (store down) and may still be active - \
                 treat it as unresolved, not closed",
            ),
            (
                "bounded-ceiling-sop-execute-cancelled",
                &[("sop", "deploy"), ("run", "run-1")],
                "sop_execute: refused — SOP 'deploy' left outside this turn (parked or pending \
                 on a dependency), which a bounded caller's tool ceiling cannot follow past this \
                 turn; run run-1 has been cancelled",
            ),
            (
                "bounded-ceiling-sop-advance-uncancelled",
                &[("run", "run-1"), ("error", "store down")],
                "sop_advance: refused — run run-1 left outside this turn (parked or pending on a \
                 dependency), which a bounded caller's tool ceiling cannot follow past this \
                 turn; the run could NOT be cancelled (store down) and may still be active - \
                 treat it as unresolved, not closed",
            ),
            (
                "bounded-ceiling-sop-advance-cancelled",
                &[("run", "run-1")],
                "sop_advance: refused — run run-1 left outside this turn (parked or pending on a \
                 dependency), which a bounded caller's tool ceiling cannot follow past this \
                 turn; the run has been cancelled",
            ),
            (
                "bounded-ceiling-sop-approve-denied",
                &[],
                "sop_approve is not available to a bounded delegate target: approval authority \
                 belongs to the calling agent's identity, not the target's.",
            ),
            (
                "bounded-ceiling-peer-unpublished",
                &[],
                "send_message_to_peer: refused — a delegated caller ceiling was declared but \
                 never published, so the recipient's turn cannot be bounded",
            ),
            (
                "bounded-ceiling-spawn-unpublished",
                &[],
                "spawn_subagent: refused — a delegated caller ceiling was declared but never \
                 published, so the child cannot be bounded",
            ),
        ];

        for (key, args, expected) in MESSAGES {
            let rendered = crate::i18n::get_cli_string_with_args(key, args)
                .unwrap_or_else(|| panic!("`{key}` is missing from locales/en/cli.ftl"));
            assert_eq!(
                &rendered, expected,
                "the wording of `{key}` must stay what the tool returned"
            );
        }
    }

    /// The guard behind the catalog move: a bounded-ceiling refusal written back as a
    /// bare literal in a tool's production code is not user-facing text that goes
    /// through Fluent (AGENTS.md, "User-Facing Text"). Reads each file's source up to
    /// its test module.
    #[test]
    fn bounded_ceiling_refusals_are_not_bare_literals_in_the_tool_sources() {
        let sources = [
            ("caller_ceiling.rs", include_str!("caller_ceiling.rs")),
            ("sop_workshop.rs", include_str!("sop_workshop.rs")),
            ("sop_execute.rs", include_str!("sop_execute.rs")),
            ("sop_advance.rs", include_str!("sop_advance.rs")),
            ("sop_approve.rs", include_str!("sop_approve.rs")),
            (
                "send_message_to_peer.rs",
                include_str!("send_message_to_peer.rs"),
            ),
            ("spawn_subagent.rs", include_str!("spawn_subagent.rs")),
        ];
        let markers = [
            "refused — this tool was registered",
            "refused — no requested tool",
            "refused — this agent job would keep",
            "refused — this job stores no",
            "refused — this job's stored",
            "refused — this stores or re-arms",
            "refused — {reason}",
            "is not available under a caller tool ceiling",
            "is not available to a bounded delegate target",
            "declared but never published",
            "left outside this",
        ];
        for (file, source) in sources {
            let production = source
                .split("#[cfg(test)]\nmod tests")
                .next()
                .expect("split always yields a first part");
            assert!(
                source.contains("#[cfg(test)]\nmod tests"),
                "{file}: the test-module marker this guard splits on is gone, so the guard \
                 would scan the tests as production code"
            );
            for marker in markers {
                assert!(
                    !production.contains(marker),
                    "{file} writes a bounded-ceiling refusal as a bare literal ({marker:?}); \
                     route it through a Fluent key in locales/en/cli.ftl"
                );
            }
        }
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

#[cfg(all(test, feature = "plugins-wasm-cranelift"))]
mod r5_namespace_tests;

// Test evidence follows the actual case through the existing registry thread.
// It owns no executable, policy, schema, or alternate registry.
#[cfg(all(test, feature = "plugins-wasm-cranelift"))]
pub(crate) mod late_tool_search_observer {
    use std::cell::RefCell;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug, serde::Serialize)]
    pub(crate) struct Event {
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
    pub(crate) struct CaseTrace(Arc<Mutex<Events>>);

    tokio::task_local! {
        static CASE: CaseTrace;
    }
    thread_local! {
        static BUILDER: RefCell<Option<CaseTrace>> = const { RefCell::new(None) };
    }

    pub(crate) struct TraceGuard(Option<CaseTrace>);

    impl Drop for TraceGuard {
        fn drop(&mut self) {
            BUILDER.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }

    pub(crate) fn capture() -> Option<CaseTrace> {
        CASE.try_with(Clone::clone)
            .ok()
            .or_else(|| BUILDER.with(|slot| slot.borrow().clone()))
    }

    pub(crate) fn enter_builder(trace: Option<CaseTrace>) -> TraceGuard {
        TraceGuard(BUILDER.with(|slot| slot.replace(trace)))
    }

    pub(crate) async fn scope_case<T>(trace: CaseTrace, body: impl Future<Output = T>) -> T {
        CASE.scope(trace, body).await
    }

    pub(crate) fn record(kind: &'static str, label: &str, first: usize, second: usize) {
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

    pub(crate) fn arc_id<T: ?Sized>(value: &Arc<T>) -> usize {
        Arc::as_ptr(value) as *const () as usize
    }

    pub(crate) fn borrowed_id<T: ?Sized>(value: &T) -> usize {
        value as *const T as *const () as usize
    }

    impl CaseTrace {
        pub(crate) fn events(&self) -> Vec<Event> {
            let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            assert!(!state.overflow, "late ToolSearch trace overflow");
            state.rows.clone()
        }

        pub(crate) fn count(&self, kind: &str, label: &str) -> usize {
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

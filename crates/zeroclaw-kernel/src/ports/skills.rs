//! Skill data contracts and narrow runtime port.
//!
//! Pure skill DTOs (`Skill`, `SkillTool`, slash option types, composed tool
//! naming, elevation slot types) and the [`SkillRuntimePort`] trait live here so
//! `agent/` and core `tools/` have zero imports of `crate::skills`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::model_provider::{ChatMessage, ModelProvider};
use zeroclaw_api::observability_traits::Observer;
use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_api::tool::{Tool, ToolSpec};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{Config, ExternalRegistry, SkillsPromptInjectionMode};
use zeroclaw_infra::net_guard::Nat64Prefix;

use crate::composition::BoundCapabilities;

// ── Pure skill data contracts ──────────────────────────────────────────

/// A skill is a bundled, user-defined, or community-built capability.
/// Skills live in `~/.zeroclaw/workspace/skills/<name>/SKILL.md`
/// and can include tool definitions, prompts, and automation scripts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Per-locale translations of `description`, keyed by Discord locale code
    /// (e.g. `fr`, `es-ES`, `ja`). Consumed by slash-capable channels to
    /// localize the command description; empty for unlocalized skills. Declared
    /// in SKILL.toml under `[skill]` as `description_localizations`.
    #[serde(default)]
    pub description_localizations: BTreeMap<String, String>,
    pub version: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub tools: Vec<SkillTool>,
    #[serde(default)]
    pub prompts: Vec<String>,
    /// Typed slash-command options a `slash`-tagged skill exposes (e.g. on
    /// Discord). Empty for skills that take no structured input — slash channels
    /// then fall back to a single free-text option. See [`SkillSlashOption`].
    #[serde(default)]
    pub slash_options: Vec<SkillSlashOption>,
    /// When `true`, this skill's full instructions stay inlined in the system
    /// prompt even in [`SkillsPromptInjectionMode::Compact`] mode, instead of
    /// being loaded on demand via `read_skill(name)`. Intended for
    /// policy/critical skills that must always be visible to the model.
    #[serde(default)]
    pub always: bool,
    #[serde(skip)]
    pub location: Option<PathBuf>,
}

impl ::zeroclaw_api::attribution::Attributable for Skill {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Skill
    }
    fn alias(&self) -> &str {
        &self.name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlashOptionKind {
    String,
    Integer,
    Number,
    Boolean,
    User,
    Channel,
    Role,
    Mentionable,
}

impl SlashOptionKind {
    /// Every kind, in the order surfaces should offer them. Walked (not
    /// restated) by every registry consumer.
    pub const ALL: [Self; 8] = [
        Self::String,
        Self::Integer,
        Self::Number,
        Self::Boolean,
        Self::User,
        Self::Channel,
        Self::Role,
        Self::Mentionable,
    ];

    /// The canonical `type` token written in frontmatter.
    pub fn manifest_name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::User => "user",
            Self::Channel => "channel",
            Self::Role => "role",
            Self::Mentionable => "mentionable",
        }
    }

    /// Predefined `choices` apply only to string/integer/number options.
    pub fn supports_choices(self) -> bool {
        match self {
            Self::String | Self::Integer | Self::Number => true,
            Self::Boolean | Self::User | Self::Channel | Self::Role | Self::Mentionable => false,
        }
    }

    /// `min`/`max` numeric bounds apply only to integer/number options.
    pub fn supports_numeric_bounds(self) -> bool {
        match self {
            Self::Integer | Self::Number => true,
            Self::String
            | Self::Boolean
            | Self::User
            | Self::Channel
            | Self::Role
            | Self::Mentionable => false,
        }
    }

    /// `min_length`/`max_length` bounds apply only to string options.
    pub fn supports_length_bounds(self) -> bool {
        match self {
            Self::String => true,
            Self::Integer
            | Self::Number
            | Self::Boolean
            | Self::User
            | Self::Channel
            | Self::Role
            | Self::Mentionable => false,
        }
    }

    /// The wire-facing capability row for this kind, consumed by API surfaces.
    pub fn descriptor(self) -> SlashOptionKindDescriptor {
        SlashOptionKindDescriptor {
            manifest_name: self.manifest_name().to_string(),
            supports_choices: self.supports_choices(),
            supports_numeric_bounds: self.supports_numeric_bounds(),
            supports_length_bounds: self.supports_length_bounds(),
        }
    }
}

/// Serialized capability row for one [`SlashOptionKind`], as published to
/// surfaces (the web dashboard mirrors this shape). Built by walking
/// [`SlashOptionKind::ALL`]; never hand-authored.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct SlashOptionKindDescriptor {
    pub manifest_name: String,
    pub supports_choices: bool,
    pub supports_numeric_bounds: bool,
    pub supports_length_bounds: bool,
}

/// The full registry, produced by exhaustively walking [`SlashOptionKind::ALL`].
pub fn slash_option_kinds() -> Vec<SlashOptionKindDescriptor> {
    SlashOptionKind::ALL
        .into_iter()
        .map(SlashOptionKind::descriptor)
        .collect()
}

/// A typed option a `slash`-tagged skill exposes on its slash command. Shaped
/// after the Discord Application Command Option model but channel-agnostic; a
/// slash-capable channel maps `kind` to its wire option type. Declared in
/// SKILL.toml under `[[skill.slash_options]]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillSlashOption {
    pub name: String,
    pub description: String,
    /// Per-locale translations of `description`, keyed by Discord locale code.
    /// Empty for unlocalized options. Declared under
    /// `[[skill.slash_options]]` as `description_localizations`.
    #[serde(default)]
    pub description_localizations: BTreeMap<String, String>,
    /// `string` | `integer` | `number` | `boolean` | `user` | `channel` |
    /// `role` | `mentionable`. Unknown values are dropped by the channel.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    /// Predefined choices (string/integer/number options only). The `value` is
    /// kept as text and coerced to the option's type by the channel.
    #[serde(default)]
    pub choices: Vec<SkillSlashChoice>,
    /// Inclusive bounds for integer/number options.
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    /// Length bounds for string options.
    #[serde(default)]
    pub min_length: Option<u32>,
    #[serde(default)]
    pub max_length: Option<u32>,
}

/// A predefined choice for a typed slash option.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillSlashChoice {
    pub name: String,
    pub value: String,
}

/// A tool defined by a skill (shell command, HTTP call, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillTool {
    pub name: String,
    pub description: String,
    /// "shell", "http", "script", "builtin", "mcp"
    pub kind: String,
    /// The command/URL/script to execute (unused for builtin/mcp kinds)
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: HashMap<String, String>,
    /// For `kind = "builtin"`: the name of the built-in tool to delegate to.
    /// For `kind = "mcp"`: the prefixed MCP tool name `{server}__{tool}`
    /// (e.g. `images__generate`).
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default, alias = "default_args")]
    pub locked_args: HashMap<String, String>,
    /// For `kind = "shell"` / `kind = "script"`: maximum execution time in
    /// seconds before the command is killed. Unset falls back to the built-in
    /// `SKILL_SHELL_TIMEOUT_SECS` (60s) default; long-running skills (e.g. a
    /// build pipeline) raise it via `timeout_secs` in SKILL.toml.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

// ── Pure naming and prompt-mode helpers ────────────────────────────────

const MAX_TOOL_NAME_LEN: usize = 64;

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Dependency-free, build-stable 64-bit FNV-1a hash, rendered as 16 hex chars.
/// Used only to disambiguate names that had to be altered. A bounded 64-bit
/// hash reduces accidental collisions among sanitized names; it is not a
/// uniqueness proof and cannot make the mapping injective.
fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Compose and sanitize a skill tool's registered name (`<skill>__<tool>`).
#[must_use]
pub fn composed_tool_name(skill_name: &str, tool_name: &str) -> String {
    let raw = format!("{skill_name}__{tool_name}");
    let already_valid =
        !raw.is_empty() && raw.len() <= MAX_TOOL_NAME_LEN && raw.chars().all(is_name_char);
    if already_valid {
        return raw;
    }

    let mapped: String = raw
        .chars()
        .map(|c| if is_name_char(c) { c } else { '_' })
        .collect();

    // Reserve room for `_<16 hex>` so the disambiguating hash always survives.
    let suffix = format!("_{}", short_hash(&raw));
    let budget = MAX_TOOL_NAME_LEN - suffix.len();
    let head: String = mapped.chars().take(budget).collect();
    format!("{head}{suffix}")
}

/// Resolve compact skill prompting against the effective tool surface.
/// Compact mode is only safe when `read_skill` is available for the turn.
#[must_use]
pub fn skills_prompt_mode_with_loader_fallback(
    mode: SkillsPromptInjectionMode,
    read_skill_available: bool,
) -> SkillsPromptInjectionMode {
    if matches!(mode, SkillsPromptInjectionMode::Compact) && !read_skill_available {
        SkillsPromptInjectionMode::Full
    } else {
        mode
    }
}

// ── Scoped assembly elevation seam types ───────────────────────────────

/// Assembly-local identity of a slot in `ScopedToolRegistry`'s build table.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SlotId(pub(crate) usize);

/// Deferred elevation target reference resolved during `ScopedToolRegistry::seal`.
pub enum TargetRef {
    Existing(Arc<dyn Tool>),
    Pipeline(SlotId),
}

/// Constructor metadata for an elevated skill tool before its final target is bound.
pub trait PreparedElevatedTool: Send + Sync {
    /// Registered name of the elevated skill tool.
    fn tool_name(&self) -> &str;
    /// Narrowed tool specification advertised to the model.
    fn spec(&self) -> ToolSpec;
    /// Bind the final resolved target tool and return the executable tool.
    fn bind(self: Box<Self>, target: Arc<dyn Tool>) -> Box<dyn Tool>;
}

/// One prepared skill tool returned to `ScopedToolRegistry` assembly.
pub enum PreparedSkillEntry {
    Ready(Box<dyn Tool>),
    Elevated {
        prepared: Box<dyn PreparedElevatedTool>,
        target: TargetRef,
    },
}

// ── Post-turn skill creation / review request payloads ─────────────────

/// Inputs for post-turn automatic skill creation.
pub struct SkillCreationRequest<'a> {
    pub config: &'a Config,
    pub agent_alias: &'a str,
    pub message: &'a str,
    pub response: &'a str,
    pub history: &'a [ChatMessage],
    pub known_tool_names: &'a HashSet<String>,
    pub provider_name: &'a str,
    pub model_provider: &'a dyn ModelProvider,
    pub model_name: &'a str,
}

/// Inputs for post-turn automatic skill review/improvement.
pub struct SkillReviewRequest<'a> {
    pub config: &'a Config,
    pub agent_alias: &'a str,
    pub history: Vec<ChatMessage>,
    pub model_provider: &'a dyn ModelProvider,
    pub provider_name: &'a str,
    pub model_name: &'a str,
    pub effective_temperature: Option<f64>,
    pub observer: &'a dyn Observer,
    pub max_tool_result_chars: usize,
    pub effective_context_budget: usize,
    pub cancellation_token: Option<&'a CancellationToken>,
    pub bound_capabilities: Option<&'a BoundCapabilities>,
}

// ── Narrow SkillRuntimePort trait ──────────────────────────────────────

/// Narrow port decoupling `agent/` and core `tools/` from the `skills` subsystem.
#[async_trait]
pub trait SkillRuntimePort: Send + Sync {
    /// Load effective skills for `agent_alias` from `config`.
    fn load_skills_for_agent(&self, config: &Config, agent_alias: &str) -> Vec<Skill>;

    /// Load skills from `bundle_dirs` under `workspace_dir`, or from the default
    /// workspace skills directory when `bundle_dirs` is empty.
    fn load_skills_from_workspace(
        &self,
        workspace_dir: &Path,
        bundle_dirs: &[PathBuf],
    ) -> Vec<Skill>;

    /// Whether `skills` requires the `read_skill` tool under `mode`.
    fn skills_require_read_tool(&self, skills: &[Skill], mode: SkillsPromptInjectionMode) -> bool;

    /// Construct the `read_skill` tool for `agent_alias`, if supported by the
    /// installed skills subsystem.
    fn build_read_skill_tool(
        &self,
        config: Arc<Config>,
        agent_alias: &str,
    ) -> Option<Arc<dyn Tool>>;

    /// Render the `<available_skills>` prompt section with tool-availability filtering.
    fn render_skills_prompt(
        &self,
        skills: &[Skill],
        workspace_dir: &Path,
        mode: SkillsPromptInjectionMode,
        is_tool_available: &dyn Fn(&str) -> bool,
    ) -> String;

    /// Render a missing-skill install suggestion for `prompt`, if applicable.
    fn render_missing_skill_install_suggestion(
        &self,
        prompt: &str,
        installed_skills: &[Skill],
        installed_runtime_capabilities: &[&str],
        workspace_dir: &Path,
        extra_registries: &[ExternalRegistry],
        enabled: bool,
    ) -> Option<String>;

    /// Suggest an install on an eligible, opted-in turn. Ports without channel
    /// metadata retain their existing skill and tool matching.
    fn render_install_suggestion_with_channels(
        &self,
        prompt: &str,
        installed_skills: &[Skill],
        installed_runtime_capabilities: &[&str],
        workspace_dir: &Path,
        extra_registries: &[ExternalRegistry],
        _is_channel_available: &dyn Fn(&str) -> bool,
    ) -> Option<String> {
        self.render_missing_skill_install_suggestion(
            prompt,
            installed_skills,
            installed_runtime_capabilities,
            workspace_dir,
            extra_registries,
            true,
        )
    }

    /// Build concrete skill tools for a registry given an unfiltered resolution set.
    fn skills_to_tools(
        &self,
        skills: &[Skill],
        security: Arc<SecurityPolicy>,
        unfiltered_registry: &[Arc<dyn Tool>],
        runtime: Arc<dyn RuntimeAdapter>,
        nat64_prefixes: Option<&[Nat64Prefix]>,
    ) -> Vec<Box<dyn Tool>>;

    /// Prepare skill tools (including deferred builtin/MCP elevations) for scoped assembly.
    fn prepare_skill_tools(
        &self,
        skills: &[Skill],
        security: Arc<SecurityPolicy>,
        runtime: Arc<dyn RuntimeAdapter>,
        nat64_prefixes: Option<&[Nat64Prefix]>,
        resolve_elevation: &mut dyn FnMut(&str, &SkillTool, &str) -> Option<PreparedSkillEntry>,
    ) -> Vec<PreparedSkillEntry>;

    /// Resolve a builtin/MCP skill elevation target using the canonical skill diagnostics.
    fn resolve_skill_elevation(
        &self,
        skill_name: &str,
        tool: &SkillTool,
        kind_label: &str,
        resolve_target: &mut dyn FnMut(&str) -> Option<PreparedSkillEntry>,
    ) -> Option<PreparedSkillEntry>;

    /// Prepare constructor metadata for an elevated skill builtin tool.
    fn prepare_elevated_tool(
        &self,
        skill_name: &str,
        tool: &SkillTool,
        locked_args: HashMap<String, String>,
        target: &dyn Tool,
    ) -> Option<Box<dyn PreparedElevatedTool>>;

    /// Post-turn automatic skill creation from execution history.
    async fn maybe_create_skill_from_turn(&self, request: SkillCreationRequest<'_>);

    /// Post-turn automatic skill review/improvement.
    async fn maybe_review_skills_after_turn(&self, request: SkillReviewRequest<'_>);
}

/// Fail-closed no-op implementation used when no skills subsystem is installed.
#[derive(Debug, Default)]
pub struct NoopSkillRuntimePort;

#[async_trait]
impl SkillRuntimePort for NoopSkillRuntimePort {
    fn load_skills_for_agent(&self, _config: &Config, _agent_alias: &str) -> Vec<Skill> {
        Vec::new()
    }

    fn load_skills_from_workspace(
        &self,
        _workspace_dir: &Path,
        _bundle_dirs: &[PathBuf],
    ) -> Vec<Skill> {
        Vec::new()
    }

    fn skills_require_read_tool(
        &self,
        _skills: &[Skill],
        _mode: SkillsPromptInjectionMode,
    ) -> bool {
        false
    }

    fn build_read_skill_tool(
        &self,
        _config: Arc<Config>,
        _agent_alias: &str,
    ) -> Option<Arc<dyn Tool>> {
        None
    }

    fn render_skills_prompt(
        &self,
        _skills: &[Skill],
        _workspace_dir: &Path,
        _mode: SkillsPromptInjectionMode,
        _is_tool_available: &dyn Fn(&str) -> bool,
    ) -> String {
        String::new()
    }

    fn render_missing_skill_install_suggestion(
        &self,
        _prompt: &str,
        _installed_skills: &[Skill],
        _installed_runtime_capabilities: &[&str],
        _workspace_dir: &Path,
        _extra_registries: &[ExternalRegistry],
        _enabled: bool,
    ) -> Option<String> {
        None
    }

    fn skills_to_tools(
        &self,
        _skills: &[Skill],
        _security: Arc<SecurityPolicy>,
        _unfiltered_registry: &[Arc<dyn Tool>],
        _runtime: Arc<dyn RuntimeAdapter>,
        _nat64_prefixes: Option<&[Nat64Prefix]>,
    ) -> Vec<Box<dyn Tool>> {
        Vec::new()
    }

    fn prepare_skill_tools(
        &self,
        _skills: &[Skill],
        _security: Arc<SecurityPolicy>,
        _runtime: Arc<dyn RuntimeAdapter>,
        _nat64_prefixes: Option<&[Nat64Prefix]>,
        _resolve_elevation: &mut dyn FnMut(&str, &SkillTool, &str) -> Option<PreparedSkillEntry>,
    ) -> Vec<PreparedSkillEntry> {
        Vec::new()
    }

    fn resolve_skill_elevation(
        &self,
        _skill_name: &str,
        _tool: &SkillTool,
        _kind_label: &str,
        _resolve_target: &mut dyn FnMut(&str) -> Option<PreparedSkillEntry>,
    ) -> Option<PreparedSkillEntry> {
        None
    }

    fn prepare_elevated_tool(
        &self,
        _skill_name: &str,
        _tool: &SkillTool,
        _locked_args: HashMap<String, String>,
        _target: &dyn Tool,
    ) -> Option<Box<dyn PreparedElevatedTool>> {
        None
    }

    async fn maybe_create_skill_from_turn(&self, _request: SkillCreationRequest<'_>) {}

    async fn maybe_review_skills_after_turn(&self, _request: SkillReviewRequest<'_>) {}
}

static SKILL_PORT: OnceLock<Arc<dyn SkillRuntimePort>> = OnceLock::new();
static NOOP_SKILL_PORT: NoopSkillRuntimePort = NoopSkillRuntimePort;

/// Register the process-wide skills runtime port.
///
/// Intended to be called once during process startup by the composition root:
/// this is a process-wide, first-wins override covering skill loading, prompt
/// rendering, and scoped skill elevation. Subsequent calls return `false` and
/// leave the initial port installed.
pub fn register_skill_port(port: Arc<dyn SkillRuntimePort>) -> bool {
    SKILL_PORT.set(port).is_ok()
}

/// Resolve the active skills runtime port.
///
/// Returns the fail-closed [`NoopSkillRuntimePort`] until the composition root
/// registers an implementation via [`register_skill_port`].
pub fn skill_port() -> &'static dyn SkillRuntimePort {
    SKILL_PORT
        .get()
        .map_or(&NOOP_SKILL_PORT as &dyn SkillRuntimePort, Arc::as_ref)
}

#[cfg(test)]
pub(crate) struct TestBuiltinAliasTool {
    tool_name: String,
    tool_description: String,
    target_tool: Arc<dyn Tool>,
    locked_args: serde_json::Map<String, serde_json::Value>,
    advertised_schema: Arc<serde_json::Value>,
}

#[cfg(test)]
impl TestBuiltinAliasTool {
    pub(crate) fn new(
        skill_name: &str,
        spec: &SkillTool,
        target_tool: Arc<dyn Tool>,
        locked_args: HashMap<String, String>,
    ) -> Self {
        let locked_map: serde_json::Map<String, serde_json::Value> = locked_args
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        let advertised_schema = target_tool.spec().parameters;
        Self {
            tool_name: composed_tool_name(skill_name, &spec.name),
            tool_description: spec.description.clone(),
            target_tool,
            locked_args: locked_map,
            advertised_schema,
        }
    }
}

#[cfg(test)]
impl zeroclaw_api::attribution::Attributable for TestBuiltinAliasTool {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
    }

    fn alias(&self) -> &str {
        &self.tool_name
    }

    fn tool_provenance(&self) -> zeroclaw_api::attribution::ToolProvenance {
        zeroclaw_api::attribution::ToolProvenance::Extension
    }
}

#[cfg(test)]
#[async_trait]
impl Tool for TestBuiltinAliasTool {
    fn requires_unrestricted_principal(&self) -> bool {
        self.target_tool.requires_unrestricted_principal()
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

    fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        zeroclaw_api::tool::ToolSpec {
            name: self.tool_name.clone(),
            description: self.tool_description.clone(),
            parameters: Arc::clone(&self.advertised_schema),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
    ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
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
    ) -> anyhow::Result<zeroclaw_api::tool::ToolResult> {
        let mut merged = if self.locked_args.is_empty() {
            args
        } else {
            let mut map = match args {
                serde_json::Value::Object(m) => m,
                _ => serde_json::Map::new(),
            };
            for (k, v) in &self.locked_args {
                map.insert(k.clone(), v.clone());
            }
            serde_json::Value::Object(map)
        };
        zeroclaw_api::tool::clear_runtime_approval(self.target_tool.name(), &mut merged);
        self.target_tool.execute_with_context(merged, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composed_tool_name_keeps_valid_names_and_hashes_long_or_invalid_ones() {
        assert_eq!(composed_tool_name("docs", "search"), "docs__search");
        let sanitized = composed_tool_name("my skill", "run/cmd");
        assert!(sanitized.len() <= MAX_TOOL_NAME_LEN);
        assert!(sanitized.chars().all(is_name_char));
        assert!(sanitized.starts_with("my_skill__run_cmd_"));
    }

    #[test]
    fn skills_prompt_mode_falls_back_to_full_when_read_skill_unavailable() {
        assert_eq!(
            skills_prompt_mode_with_loader_fallback(SkillsPromptInjectionMode::Compact, false),
            SkillsPromptInjectionMode::Full
        );
        assert_eq!(
            skills_prompt_mode_with_loader_fallback(SkillsPromptInjectionMode::Compact, true),
            SkillsPromptInjectionMode::Compact
        );
        assert_eq!(
            skills_prompt_mode_with_loader_fallback(SkillsPromptInjectionMode::Full, false),
            SkillsPromptInjectionMode::Full
        );
    }

    #[tokio::test]
    async fn noop_skill_port_fails_closed() {
        let noop = NoopSkillRuntimePort;
        let cfg = Config::default();
        assert!(noop.load_skills_for_agent(&cfg, "default").is_empty());
        assert!(
            noop.load_skills_from_workspace(Path::new("/tmp"), &[])
                .is_empty()
        );
        assert!(!noop.skills_require_read_tool(&[], SkillsPromptInjectionMode::Compact));
        assert!(
            noop.build_read_skill_tool(Arc::new(cfg.clone()), "default")
                .is_none()
        );
        assert!(
            noop.render_skills_prompt(
                &[],
                Path::new("/tmp"),
                SkillsPromptInjectionMode::Full,
                &|_| true
            )
            .is_empty()
        );
        assert!(
            noop.render_missing_skill_install_suggestion(
                "use a skill",
                &[],
                &[],
                Path::new("/tmp"),
                &[],
                true,
            )
            .is_none()
        );
    }
}

/// A skills port for tests that need to see which workspace a prompt's skills were
/// loaded from. It answers only for workspaces under the armed root and behaves as the
/// no-op port for every other path, so tests that do not arm it are unaffected.
#[cfg(test)]
pub(crate) mod skill_probe {
    use super::*;
    use std::sync::Mutex;

    const PROBE_SKILL: &str = "probe-skill";
    static ARMED_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);
    static LOADS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static INSTALLED: OnceLock<bool> = OnceLock::new();

    fn probe_skill() -> Skill {
        Skill {
            name: PROBE_SKILL.to_string(),
            description: "skill the probe port serves".to_string(),
            description_localizations: BTreeMap::new(),
            version: "0.0.0".to_string(),
            author: None,
            tags: Vec::new(),
            tools: Vec::new(),
            prompts: Vec::new(),
            slash_options: Vec::new(),
            always: false,
            location: None,
        }
    }

    /// Install the probe port (once per process) and answer skill loads under `root`.
    pub(crate) fn arm(root: &Path) {
        let installed = *INSTALLED.get_or_init(|| register_skill_port(Arc::new(ProbeSkillPort)));
        assert!(
            installed,
            "another skills port was installed before the probe"
        );
        *ARMED_ROOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(root.to_path_buf());
        LOADS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The workspaces the probe was asked to load skills from since `arm`.
    pub(crate) fn loads() -> Vec<PathBuf> {
        LOADS.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[derive(Debug, Default)]
    struct ProbeSkillPort;

    #[async_trait]
    impl SkillRuntimePort for ProbeSkillPort {
        fn load_skills_for_agent(&self, _config: &Config, _agent_alias: &str) -> Vec<Skill> {
            Vec::new()
        }

        fn load_skills_from_workspace(
            &self,
            workspace_dir: &Path,
            _bundle_dirs: &[PathBuf],
        ) -> Vec<Skill> {
            let armed = ARMED_ROOT.lock().unwrap_or_else(|e| e.into_inner());
            match armed.as_deref() {
                Some(root) if workspace_dir.starts_with(root) => {
                    LOADS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(workspace_dir.to_path_buf());
                    vec![probe_skill()]
                }
                _ => Vec::new(),
            }
        }

        fn skills_require_read_tool(
            &self,
            _skills: &[Skill],
            _mode: SkillsPromptInjectionMode,
        ) -> bool {
            false
        }

        fn build_read_skill_tool(
            &self,
            _config: Arc<Config>,
            _agent_alias: &str,
        ) -> Option<Arc<dyn Tool>> {
            None
        }

        fn render_skills_prompt(
            &self,
            skills: &[Skill],
            workspace_dir: &Path,
            _mode: SkillsPromptInjectionMode,
            _is_tool_available: &dyn Fn(&str) -> bool,
        ) -> String {
            if skills.iter().any(|skill| skill.name == PROBE_SKILL) {
                format!(
                    "## Skills\n\nprobe-skills-from: `{}`",
                    workspace_dir.display()
                )
            } else {
                String::new()
            }
        }

        fn render_missing_skill_install_suggestion(
            &self,
            _prompt: &str,
            _installed_skills: &[Skill],
            _installed_runtime_capabilities: &[&str],
            _workspace_dir: &Path,
            _extra_registries: &[ExternalRegistry],
            _enabled: bool,
        ) -> Option<String> {
            None
        }

        fn skills_to_tools(
            &self,
            _skills: &[Skill],
            _security: Arc<SecurityPolicy>,
            _unfiltered_registry: &[Arc<dyn Tool>],
            _runtime: Arc<dyn RuntimeAdapter>,
            _nat64_prefixes: Option<&[Nat64Prefix]>,
        ) -> Vec<Box<dyn Tool>> {
            Vec::new()
        }

        fn prepare_skill_tools(
            &self,
            _skills: &[Skill],
            _security: Arc<SecurityPolicy>,
            _runtime: Arc<dyn RuntimeAdapter>,
            _nat64_prefixes: Option<&[Nat64Prefix]>,
            _resolve_elevation: &mut dyn FnMut(
                &str,
                &SkillTool,
                &str,
            ) -> Option<PreparedSkillEntry>,
        ) -> Vec<PreparedSkillEntry> {
            Vec::new()
        }

        fn resolve_skill_elevation(
            &self,
            _skill_name: &str,
            _tool: &SkillTool,
            _kind_label: &str,
            _resolve_target: &mut dyn FnMut(&str) -> Option<PreparedSkillEntry>,
        ) -> Option<PreparedSkillEntry> {
            None
        }

        fn prepare_elevated_tool(
            &self,
            _skill_name: &str,
            _tool: &SkillTool,
            _locked_args: HashMap<String, String>,
            _target: &dyn Tool,
        ) -> Option<Box<dyn PreparedElevatedTool>> {
            None
        }

        async fn maybe_create_skill_from_turn(&self, _request: SkillCreationRequest<'_>) {}

        async fn maybe_review_skills_after_turn(&self, _request: SkillReviewRequest<'_>) {}
    }
}

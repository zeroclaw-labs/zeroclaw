use crate::agent::personality;
use crate::identity;
use crate::ports::skills::Skill;
use crate::security::AutonomyLevel;
use crate::tools::Tool;
use anyhow::Result;
use chrono::{DateTime, Datelike, Local, TimeZone};
use std::fmt::Write;
use std::path::Path;
use zeroclaw_config::schema::IdentityConfig;

/// Closed identifier supplied by a trusted interaction client. The identifier
/// selects host-owned descriptive semantics; it never carries prompt prose or
/// capability claims from the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionSurface {
    ZerocodeCode,
}

impl InteractionSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ZerocodeCode => "zerocode_code",
        }
    }

    pub fn from_persisted(value: &str) -> Option<Self> {
        match value {
            "zerocode_code" => Some(Self::ZerocodeCode),
            _ => None,
        }
    }

    /// Resolve the client identifier into the canonical host-owned facts that
    /// may be described to the model.
    pub fn resolve(self) -> InteractionContext {
        match self {
            Self::ZerocodeCode => InteractionContext {
                surface: self,
                mode: InteractionMode::InteractiveCoding,
                response_delivery: ResponseDelivery::CurrentTranscript,
                workspace: WorkspaceBinding::ActiveSessionWorkingDirectory,
                tools_and_approvals: ToolAuthority::RuntimeEnforced,
                memory: MemoryAccess::PersistentMemoryDisabled,
                persistence: SessionPersistence::HostStoredTranscript,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionMode {
    InteractiveCoding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseDelivery {
    CurrentTranscript,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceBinding {
    ActiveSessionWorkingDirectory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAuthority {
    RuntimeEnforced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAccess {
    PersistentMemoryDisabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPersistence {
    HostStoredTranscript,
}

/// Product-neutral description of the active user-facing interaction harness.
/// All fields are resolved by ZeroClaw from a closed surface identifier and
/// canonical session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionContext {
    surface: InteractionSurface,
    mode: InteractionMode,
    response_delivery: ResponseDelivery,
    workspace: WorkspaceBinding,
    tools_and_approvals: ToolAuthority,
    memory: MemoryAccess,
    persistence: SessionPersistence,
}

/// Header both identity renderers (the direct `append_project_context` and the
/// channel `IdentitySection`) emit at a section boundary — the single source
/// for the identity-zone lookup in `system_prompt::project_context_zone`.
pub(crate) const PROJECT_CONTEXT_HEADER: &str = "## Project Context\n\n";

pub(crate) const TIMESTAMP_ORIENTATION: &str = "This is an interactive conversation with a user; a leading `[CURRENT DATE & TIME: ...]` line on their message is timestamp metadata added by the runtime, not log or API data — treat it as an ordinary conversational message and respond naturally and directly.\n\n";

pub(crate) fn append_timestamp_orientation(prompt: &mut String) {
    prompt.push_str(TIMESTAMP_ORIENTATION);
}

const USER_TIMESTAMP_OPEN: &str = "[CURRENT DATE & TIME: ";
const USER_TIMESTAMP_CLOSE: &str = "]\n\n";

/// Prefixes a user message with a `[CURRENT DATE & TIME: ...]` line. This
/// per-turn line, not the system prompt, is where the model gets the time of
/// day; see `SystemPromptBuilder::with_defaults`.
pub(crate) fn timestamp_user_message<Tz>(now: &DateTime<Tz>, message: &str) -> String
where
    Tz: TimeZone,
    Tz::Offset: std::fmt::Display,
{
    format!(
        "{USER_TIMESTAMP_OPEN}{}{USER_TIMESTAMP_CLOSE}{message}",
        now.format("%Y-%m-%d %H:%M:%S %Z")
    )
}

/// The message a user typed, without the timestamp line that
/// `timestamp_user_message` put in front of it. Text that does not start
/// with that line is returned unchanged.
pub fn strip_user_message_timestamp(message: &str) -> &str {
    message
        .strip_prefix(USER_TIMESTAMP_OPEN)
        .and_then(|rest| {
            let (stamp, typed) = rest.split_once(USER_TIMESTAMP_CLOSE)?;
            (!stamp.contains('\n')).then_some(typed)
        })
        .unwrap_or(message)
}

pub struct PromptContext<'a> {
    pub workspace_dir: &'a Path,
    pub agent_workspace_dir: &'a Path,
    pub model_name: &'a str,
    pub tools: &'a [Box<dyn Tool>],
    /// Render-time projection of unselected built-in schemas. Execution still
    /// resolves the complete policy-admitted registry.
    pub hidden_builtin_names: Option<&'a std::collections::HashSet<String>>,
    pub skills: &'a [Skill],
    pub skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    pub identity_config: Option<&'a IdentityConfig>,
    pub interaction: Option<&'a InteractionContext>,
    pub dispatcher_instructions: &'a str,
    /// True when the provider request carries native tool specs. In that mode
    /// the prompt must not duplicate the same tool catalog in prose.
    pub sends_native_tool_specs: bool,
    /// Pre-rendered security policy summary for inclusion in the Safety
    /// prompt section.  When present, the LLM sees the concrete constraints
    /// (allowed commands, forbidden paths, autonomy level) so it can plan
    /// tool calls without trial-and-error.
    pub security_summary: Option<String>,
    /// Autonomy level the prompt describes. Full autonomy omits "ask before
    /// acting" instructions so the model executes tools directly without
    /// simulating approval. Policy-aware builders separately supply any
    /// `always_ask` exceptions without expanding this public context struct.
    pub autonomy_level: AutonomyLevel,
    /// False for isolated / ACP sessions created with `exclude_memory: true`.
    /// Mirrors `system_prompt::build_system_prompt_with_mode_and_autonomy`'s
    /// `inject_memory` flag so both prompt builders enforce one policy: when
    /// it is false, `MEMORY.md` is not injected into the provider-visible
    /// system prompt.
    pub inject_memory: bool,
    /// The shell the runtime adapter will spawn, or `None` for a shell-less
    /// runtime (which omits the `Shell:` field and the dialect guidance).
    /// Resolved from `RuntimeAdapter::shell_profile` so the reported shell
    /// cannot drift from the executed one.
    pub shell_profile: Option<zeroclaw_api::runtime_traits::ShellProfile>,
    /// Pre-rendered `IdentitySection` text. A long-lived session renders its
    /// personality files once and passes the same text every turn, so an edit
    /// to `AGENTS.md`/`SOUL.md`/... mid-session does not change the system
    /// prompt (and with it every provider prompt-cache entry hashed behind
    /// it) for each live session on its next turn. `None` reads the files
    /// now. See [`render_identity_section`].
    pub identity_snapshot: Option<&'a str>,
}

/// Render the `## Project Context` block from the agent workspace's
/// personality files (or its AIEOS identity). This reads the files from disk
/// on every call; callers that build a prompt repeatedly for one session
/// should render once and pass the text through
/// [`PromptContext::identity_snapshot`].
pub fn render_identity_section(
    identity_config: Option<&IdentityConfig>,
    agent_workspace_dir: &Path,
    inject_memory: bool,
) -> String {
    let profile = if inject_memory {
        personality::load_personality(agent_workspace_dir)
    } else {
        personality::load_personality_files(
            agent_workspace_dir,
            &personality::personality_files_without_memory(),
        )
    };
    render_identity_with_profile(identity_config, agent_workspace_dir, &profile).text
}

/// The text and source-file names belong to the same historical read. Disk
/// remains canonical for new renders; this manifest describes the cached text.
#[derive(Debug)]
pub(crate) struct IdentitySnapshot {
    pub text: String,
    pub files: Vec<String>,
    has_aieos: bool,
}

impl IdentitySnapshot {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && !self.has_aieos
    }
}

/// Unlike the legacy renderer, session capture must not freeze read failures.
pub(crate) fn render_identity_snapshot(
    identity_config: Option<&IdentityConfig>,
    agent_workspace_dir: &Path,
    inject_memory: bool,
) -> Result<IdentitySnapshot> {
    let filenames = if inject_memory {
        personality::PERSONALITY_FILES.to_vec()
    } else {
        personality::personality_files_without_memory()
    };
    let profile = capture_personality_profile(agent_workspace_dir, &filenames)?;
    let aieos = if let Some(config) = identity_config
        && identity::is_aieos_configured(config)
    {
        match identity::load_aieos_identity(config, agent_workspace_dir) {
            Ok(Some(aieos)) => Some(aieos),
            // The configuration guard excludes the loader's unconfigured case.
            // A configured identity must load before a session can cache it.
            Ok(None) => {
                anyhow::bail!("Could not load AIEOS identity: no configured identity loaded")
            }
            Err(error) => anyhow::bail!("Could not load AIEOS identity: {error}"),
        }
    } else {
        None
    };
    Ok(render_identity_with_aieos(&profile, aieos.as_ref()))
}

/// How many times a capture is retried when a skipped file turns out to
/// have text on the recheck (an editor saving it mid-read).
const PERSONALITY_CAPTURE_ATTEMPTS: usize = 3;

/// The shared loader treats an unreadable or empty file like a missing one.
/// Recheck only the files it skipped: one that exists but cannot be read
/// fails the capture, and one that now has text means the file changed
/// during the read, so the whole profile is read again rather than pinning
/// a snapshot that lacks it.
fn capture_personality_profile(
    agent_workspace_dir: &Path,
    filenames: &[&str],
) -> Result<personality::PersonalityProfile> {
    capture_personality_profile_with(agent_workspace_dir, || {
        personality::load_personality_files(agent_workspace_dir, filenames)
    })
}

fn capture_personality_profile_with(
    agent_workspace_dir: &Path,
    mut load: impl FnMut() -> personality::PersonalityProfile,
) -> Result<personality::PersonalityProfile> {
    let mut changed = None;
    for _ in 0..PERSONALITY_CAPTURE_ATTEMPTS {
        let profile = load();
        changed = None;
        for name in &profile.missing {
            match std::fs::read_to_string(agent_workspace_dir.join(name)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    anyhow::bail!("Could not read personality file {name}: {error}");
                }
                Ok(raw) if !raw.trim().is_empty() => {
                    changed = Some(name.clone());
                    break;
                }
                _ => {}
            }
        }
        if changed.is_none() {
            return Ok(profile);
        }
    }
    let name = changed.unwrap_or_default();
    anyhow::bail!("Personality file {name} kept changing while it was being read")
}

fn render_identity_with_profile(
    identity_config: Option<&IdentityConfig>,
    agent_workspace_dir: &Path,
    profile: &personality::PersonalityProfile,
) -> IdentitySnapshot {
    let aieos = if let Some(config) = identity_config
        && identity::is_aieos_configured(config)
    {
        identity::load_aieos_identity(config, agent_workspace_dir)
            .ok()
            .flatten()
    } else {
        None
    };
    render_identity_with_aieos(profile, aieos.as_ref())
}

fn render_identity_with_aieos(
    profile: &personality::PersonalityProfile,
    aieos: Option<&identity::AieosIdentity>,
) -> IdentitySnapshot {
    let mut prompt = String::from(PROJECT_CONTEXT_HEADER);
    let mut has_aieos = false;
    if let Some(aieos) = aieos {
        let rendered = identity::aieos_to_system_prompt(aieos);
        if !rendered.is_empty() {
            prompt.push_str(&rendered);
            prompt.push_str("\n\n");
            has_aieos = true;
        }
    }

    if !has_aieos {
        prompt.push_str(
            "The following workspace files define your identity, behavior, and context.\n\n",
        );
    }

    prompt.push_str(&profile.render());
    IdentitySnapshot {
        text: prompt,
        files: profile.files.iter().map(|file| file.name.clone()).collect(),
        has_aieos,
    }
}

/// Model-facing Full-autonomy approval contract used by [`SafetySection`].
/// ReadOnly is not prompted. Uncovered Full tools are auto-approved.
/// `always_ask` still prompts, or fails closed when no approver is present.
fn full_autonomy_safety_lines(always_ask: &[String]) -> String {
    let mut lines = String::from(
        "- Full autonomy auto-approves tools that are not listed in `always_ask`.\n\
         - Read-only mode is not prompted; execution is blocked elsewhere.\n",
    );
    if always_ask.iter().any(|tool| tool == "*") {
        lines.push_str(
            "- `always_ask` is set to `*`, so every tool still requires operator approval, or fails closed when no approver is present. Do not assume a tool can run without approval.\n",
        );
    } else if always_ask.is_empty() {
        lines.push_str(
            "- No tools are listed in `always_ask`.\n\
             - Execute tools and actions directly — no extra approval needed.\n\
             - You have full access to all configured tools. Use them confidently to accomplish tasks.\n",
        );
    } else {
        lines.push_str(
            "- These tools still require operator approval, or fail closed when no approver is present: ",
        );
        lines.push_str(&always_ask.join(", "));
        lines.push_str(
            ".\n- Execute uncovered tools directly — no extra approval needed for those.\n",
        );
    }
    lines.push_str(
        "- Only refuse an action if the runtime explicitly rejects it — do not preemptively decline.",
    );
    lines
}

pub trait PromptSection: Send + Sync {
    fn name(&self) -> &str;
    fn build(&self, ctx: &PromptContext<'_>) -> Result<String>;

    /// Build with canonical approval-policy details when the caller has them.
    /// The default preserves compatibility for third-party prompt sections.
    fn build_with_approval_policy(
        &self,
        ctx: &PromptContext<'_>,
        _always_ask: &[String],
    ) -> Result<String> {
        self.build(ctx)
    }
}

#[derive(Default)]
pub struct SystemPromptBuilder {
    sections: Vec<Box<dyn PromptSection>>,
}

impl SystemPromptBuilder {
    /// Sections every long-lived agent session shares. `DateTimeSection` is
    /// deliberately absent: it renders `Local::now()`, so the system block's
    /// content (and with it every provider prompt-cache entry hashed behind
    /// it) would change once a day per session. The per-turn
    /// `[CURRENT DATE & TIME]` user-message prefix is the authoritative
    /// clock, so the cached system prefix stays byte-stable. Builders that
    /// also want the date in the system prompt opt in by adding the section
    /// explicitly.
    pub fn with_defaults() -> Self {
        Self {
            sections: vec![
                Box::new(InteractionSection),
                Box::new(IdentitySection),
                Box::new(ToolHonestySection),
                Box::new(ToolsSection),
                Box::new(SafetySection),
                Box::new(ShellSection),
                Box::new(SkillsSection),
                Box::new(WorkspaceSection),
                Box::new(RuntimeSection),
                Box::new(ChannelMediaSection),
            ],
        }
    }

    pub fn add_section(mut self, section: Box<dyn PromptSection>) -> Self {
        self.sections.push(section);
        self
    }

    pub fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        self.build_with_approval_policy(ctx, &[])
    }

    /// Render built-in policy-aware sections from the same `always_ask`
    /// values that execution enforces, while leaving custom sections source
    /// compatible through `PromptSection`'s default method.
    pub fn build_with_approval_policy(
        &self,
        ctx: &PromptContext<'_>,
        always_ask: &[String],
    ) -> Result<String> {
        let mut output = String::new();
        for section in &self.sections {
            let part = section.build_with_approval_policy(ctx, always_ask)?;
            if part.trim().is_empty() {
                continue;
            }
            output.push_str(part.trim_end());
            output.push_str("\n\n");
        }
        Ok(output)
    }
}

pub struct IdentitySection;
pub struct InteractionSection;
pub struct ToolHonestySection;
pub struct ToolsSection;
pub struct SafetySection;
pub struct SkillsSection;
pub struct WorkspaceSection;
pub struct RuntimeSection;
pub struct ShellSection;
/// Renders the current local date. Opt-in only: it re-reads the clock on
/// every render, so including it in a cached system prompt invalidates the
/// prompt-cache prefix for every session once a day. Long-lived sessions get
/// the date from the per-turn user-message prefix instead; see
/// `SystemPromptBuilder::with_defaults`.
pub struct DateTimeSection;
pub struct ChannelMediaSection;

impl PromptSection for InteractionSection {
    fn name(&self) -> &str {
        "interaction"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        let Some(interaction) = ctx.interaction else {
            return Ok(String::new());
        };

        let surface = match interaction.surface {
            InteractionSurface::ZerocodeCode => "ZeroCode Code (ACP)",
        };
        let mode = match interaction.mode {
            InteractionMode::InteractiveCoding => "interactive coding session",
        };
        let response_delivery = match interaction.response_delivery {
            ResponseDelivery::CurrentTranscript => "shown in the current ZeroCode transcript",
        };
        let workspace = match interaction.workspace {
            WorkspaceBinding::ActiveSessionWorkingDirectory => {
                "the active session working directory"
            }
        };
        let tools_and_approvals = match interaction.tools_and_approvals {
            ToolAuthority::RuntimeEnforced => {
                "provided and enforced by the ZeroClaw runtime; this description grants no capabilities"
            }
        };
        let memory = match interaction.memory {
            MemoryAccess::PersistentMemoryDisabled => {
                "persistent memory is unavailable in this session"
            }
        };
        let persistence = match interaction.persistence {
            SessionPersistence::HostStoredTranscript => {
                "conversation history is stored by the host for resume"
            }
        };

        Ok(format!(
            "## Interaction Context\n\n\
             Surface: {surface}\n\
             Mode: {mode}\n\
             User messages: direct conversation, not API payloads or log records\n\
             Response delivery: {response_delivery}\n\
             Workspace: {workspace}\n\
             Tools and approvals: {tools_and_approvals}\n\
             Memory: {memory}\n\
             Session persistence: {persistence}"
        ))
    }
}

impl PromptSection for IdentitySection {
    fn name(&self) -> &str {
        "identity"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        if let Some(snapshot) = ctx.identity_snapshot {
            return Ok(snapshot.to_string());
        }
        Ok(render_identity_section(
            ctx.identity_config,
            ctx.agent_workspace_dir,
            ctx.inject_memory,
        ))
    }
}

impl PromptSection for ToolHonestySection {
    fn name(&self) -> &str {
        "tool_honesty"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        if ctx.tools.is_empty() {
            return Ok(String::new());
        }

        Ok(
            "## CRITICAL: Tool Honesty\n\n\
             - NEVER fabricate, invent, or guess tool results. If a tool returns empty results, say \"No results found.\"\n\
             - If a tool call fails, report the error — never make up data to fill the gap.\n\
             - When unsure whether a tool call succeeded, ask the user rather than guessing."
                .into(),
        )
    }
}

impl PromptSection for ToolsSection {
    fn name(&self) -> &str {
        "tools"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        if ctx.tools.is_empty() {
            return Ok(String::new());
        }
        if ctx.sends_native_tool_specs {
            return Ok(ctx.dispatcher_instructions.to_string());
        }

        let mut out = String::from("## Tools\n\n");
        for tool in ctx.tools {
            if ctx
                .hidden_builtin_names
                .is_some_and(|names| names.contains(tool.name()))
            {
                continue;
            }
            let i18n_description = crate::i18n::get_tool_description(tool.name());
            let desc = i18n_description.unwrap_or_else(|| tool.description());
            let _ = writeln!(
                out,
                "- **{}**: {}\n  Parameters: `{}`",
                tool.name(),
                desc,
                tool.parameters_schema()
            );
        }
        if !ctx.dispatcher_instructions.is_empty() {
            out.push('\n');
            out.push_str(ctx.dispatcher_instructions);
        }
        Ok(out)
    }
}

impl PromptSection for SafetySection {
    fn name(&self) -> &str {
        "safety"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        self.build_with_approval_policy(ctx, &[])
    }

    fn build_with_approval_policy(
        &self,
        ctx: &PromptContext<'_>,
        always_ask: &[String],
    ) -> Result<String> {
        let mut out = String::from("## Safety\n\n- Do not exfiltrate private data.\n");

        // Omit generic "ask before acting" instructions when autonomy is Full —
        // mirrors build_system_prompt_with_mode_and_autonomy. `always_ask`
        // exceptions are spelled out in the Full branch below.
        if ctx.autonomy_level != AutonomyLevel::Full {
            out.push_str(
                "- Do not run destructive commands without asking.\n\
                 - Do not bypass oversight or approval mechanisms.\n",
            );
        }

        // Deletion advice follows the dialect: `trash` is POSIX-only, so
        // recommending it to a PowerShell or `cmd.exe` session would name a
        // command that is not there.
        out.push_str(ctx.shell_profile.as_ref().map_or(
            zeroclaw_api::runtime_traits::POSIX_DELETION_GUIDANCE,
            zeroclaw_api::runtime_traits::ShellProfile::safe_deletion_guidance,
        ));
        match ctx.autonomy_level {
            AutonomyLevel::Full => out.push_str(&full_autonomy_safety_lines(always_ask)),
            AutonomyLevel::ReadOnly => {
                out.push_str(
                    "- This runtime is read-only. Write operations will be rejected by the runtime if attempted.\n\
                     - Use read-only tools freely and confidently.",
                );
            }
            AutonomyLevel::Supervised => {
                out.push_str(
                    "- Ask for approval when the runtime policy requires it for the specific action.\n\
                     - Do not preemptively refuse actions — attempt them and let the runtime enforce restrictions.\n\
                     - Use available tools confidently; the security policy will enforce boundaries.",
                );
            }
        }

        // Append concrete security policy constraints when available.
        // This tells the LLM exactly what commands are allowed, which paths
        // are off-limits, etc. — preventing wasteful trial-and-error.
        if let Some(ref summary) = ctx.security_summary {
            out.push_str("\n\n### Active Security Policy\n\n");
            out.push_str(summary);
        }

        Ok(out)
    }
}

impl PromptSection for SkillsSection {
    fn name(&self) -> &str {
        "skills"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        let mode = crate::ports::skills::skills_prompt_mode_with_loader_fallback(
            ctx.skills_prompt_mode,
            ctx.tools.iter().any(|tool| tool.name() == "read_skill"),
        );
        Ok(crate::ports::skills::skill_port().render_skills_prompt(
            ctx.skills,
            ctx.workspace_dir,
            mode,
            &|name| ctx.tools.iter().any(|tool| tool.name() == name),
        ))
    }
}

impl PromptSection for WorkspaceSection {
    fn name(&self) -> &str {
        "workspace"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        Ok(format!(
            "## Workspace\n\nWorking directory: `{}`",
            ctx.workspace_dir.display()
        ))
    }
}

impl PromptSection for RuntimeSection {
    fn name(&self) -> &str {
        "runtime"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        let host =
            hostname::get().map_or_else(|_| "unknown".into(), |h| h.to_string_lossy().to_string());
        // The shell sits next to the OS because the OS alone does not
        // determine it: on Windows `cmd.exe` and PowerShell are both
        // reachable. Omitted for shell-less runtimes.
        match &ctx.shell_profile {
            Some(profile) => Ok(format!(
                "## Runtime\n\nHost: {host} | OS: {} | Shell: {} | Model: {}",
                std::env::consts::OS,
                profile.name,
                ctx.model_name
            )),
            None => Ok(format!(
                "## Runtime\n\nHost: {host} | OS: {} | Model: {}",
                std::env::consts::OS,
                ctx.model_name
            )),
        }
    }
}

impl PromptSection for ShellSection {
    fn name(&self) -> &str {
        "shell"
    }

    fn build(&self, ctx: &PromptContext<'_>) -> Result<String> {
        // Only when a registered tool takes a model-authored command: the
        // syntax list is dead weight otherwise. An empty string is dropped by
        // the builder, so this section costs nothing when skipped.
        if !zeroclaw_api::runtime_traits::needs_shell_dialect_guidance(
            ctx.tools.iter().map(|tool| tool.name()),
        ) {
            return Ok(String::new());
        }
        Ok(ctx
            .shell_profile
            .as_ref()
            .map(zeroclaw_api::runtime_traits::ShellProfile::prompt_section)
            .unwrap_or_default())
    }
}

impl PromptSection for DateTimeSection {
    fn name(&self) -> &str {
        "datetime"
    }

    fn build(&self, _ctx: &PromptContext<'_>) -> Result<String> {
        let now = Local::now();
        // Force Gregorian year to avoid confusion with local calendars (e.g. Buddhist calendar).
        let (year, month, day) = (now.year(), now.month(), now.day());

        Ok(format!(
            "## CRITICAL CONTEXT: CURRENT DATE\n\n\
             The following is the ABSOLUTE TRUTH regarding the current date. \
             Use this for all relative time calculations (e.g. \"last 7 days\").\n\n\
             Date: {year:04}-{month:02}-{day:02}\n\
             UTC offset: {}",
            now.format("%:z")
        ))
    }
}

impl PromptSection for ChannelMediaSection {
    fn name(&self) -> &str {
        "channel_media"
    }

    fn build(&self, _ctx: &PromptContext<'_>) -> Result<String> {
        Ok("## Channel Media Markers\n\n\
            Messages from channels may contain media markers:\n\
            - `[Voice] <text>` — The user sent a voice/audio message that has already been transcribed to text. Respond to the transcribed content directly.\n\
            - `[IMAGE:<path>]` — An image attachment, processed by the vision pipeline.\n\
            - `[Document: <name>] <path>` — A file attachment saved to the workspace."
            .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use zeroclaw_api::tool::Tool;

    #[test]
    fn personality_capture_rereads_a_file_that_gained_text_during_the_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("SOUL.md"), "be kind").unwrap();
        let mut loads = 0;
        let profile = capture_personality_profile_with(dir.path(), || {
            loads += 1;
            if loads == 1 {
                // The first read saw the file mid-save, empty.
                personality::PersonalityProfile {
                    missing: vec!["SOUL.md".to_string()],
                    ..Default::default()
                }
            } else {
                personality::load_personality_files(dir.path(), &["SOUL.md"])
            }
        })
        .unwrap();
        assert_eq!(loads, 2);
        assert!(profile.missing.is_empty());
        assert_eq!(profile.files[0].content, "be kind");
    }

    #[test]
    fn personality_capture_fails_when_a_file_keeps_changing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("SOUL.md"), "be kind").unwrap();
        let mut loads = 0;
        let error = capture_personality_profile_with(dir.path(), || {
            loads += 1;
            personality::PersonalityProfile {
                missing: vec!["SOUL.md".to_string()],
                ..Default::default()
            }
        })
        .unwrap_err();
        assert_eq!(loads, PERSONALITY_CAPTURE_ATTEMPTS);
        assert!(error.to_string().contains("SOUL.md"), "{error}");
    }

    #[test]
    fn personality_capture_accepts_files_that_are_really_missing_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("USER.md"), "  \n").unwrap();
        let profile = capture_personality_profile(dir.path(), &["SOUL.md", "USER.md"]).unwrap();
        assert_eq!(profile.missing, ["SOUL.md", "USER.md"]);
    }

    zeroclaw_api::mock_tool_attribution!(TestTool);
    zeroclaw_api::mock_tool_attribution!(ReadSkillTestTool);
    zeroclaw_api::mock_tool_attribution!(ShellTestTool);
    zeroclaw_api::mock_tool_attribution!(CronAddTestTool);
    zeroclaw_api::mock_tool_attribution!(SkillToolTestTool);

    struct TestTool;
    struct ReadSkillTestTool;
    /// Stands in for the real `shell` tool: `ShellSection` keys on the name.
    struct ShellTestTool;
    /// Stands in for `cron_add`, which also takes a model-authored command.
    struct CronAddTestTool;
    struct SkillToolTestTool(&'static str);

    #[async_trait]
    impl Tool for SkillToolTestTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "registered skill tool"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    #[async_trait]
    impl Tool for ShellTestTool {
        fn name(&self) -> &str {
            "shell"
        }

        fn description(&self) -> &str {
            "Execute a shell command in the workspace directory"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    #[async_trait]
    impl Tool for CronAddTestTool {
        fn name(&self) -> &str {
            "cron_add"
        }

        fn description(&self) -> &str {
            "Schedule a recurring shell command"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    #[async_trait]
    impl Tool for TestTool {
        fn name(&self) -> &str {
            "test_tool"
        }

        fn description(&self) -> &str {
            "tool desc"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    #[async_trait]
    impl Tool for ReadSkillTestTool {
        fn name(&self) -> &str {
            "read_skill"
        }

        fn description(&self) -> &str {
            "load skill instructions"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "ok".into(),
                error: None,
            })
        }
    }

    /// Builds an `IdentitySection` prompt over a temp workspace that contains
    /// both a `MEMORY.md` sentinel and a `SOUL.md` control file, at the given
    /// `inject_memory` setting. Returns the rendered section.
    #[cfg(test)]
    fn identity_section_with_memory_sentinel(inject_memory: bool) -> (String, std::path::PathBuf) {
        let workspace =
            std::env::temp_dir().join(format!("zeroclaw_prompt_mem_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("MEMORY.md"), "MEMORY_MD_SENTINEL_9341").unwrap();
        std::fs::write(workspace.join("SOUL.md"), "SOUL_MD_CONTROL_9341").unwrap();

        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: &workspace,
            agent_workspace_dir: &workspace,
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = IdentitySection.build(&ctx).unwrap();
        (output, workspace)
    }

    /// An isolated / ACP session (`exclude_memory: true` => `inject_memory:
    /// false`) must not leak curated `MEMORY.md` content into the
    /// provider-visible system prompt. The picker/Help copy promises
    /// "persistent memory isolated"; this is the prompt-side half of that
    /// guarantee.
    #[test]
    fn identity_section_omits_memory_md_when_inject_memory_false() {
        let (output, workspace) = identity_section_with_memory_sentinel(false);

        assert!(
            !output.contains("MEMORY_MD_SENTINEL_9341"),
            "MEMORY.md content must be absent when inject_memory is false, got:\n{output}"
        );
        // Positive control in the same direction: the section is not simply
        // empty, so the assertion above cannot pass vacuously.
        assert!(
            output.contains("SOUL_MD_CONTROL_9341"),
            "non-memory personality files must still load when inject_memory is false, got:\n{output}"
        );

        let _ = std::fs::remove_dir_all(workspace);
    }

    /// The Chat path (`exclude_memory: false`) is unchanged: curated memory
    /// still reaches the prompt. Guards against "fix" the gate by always
    /// dropping MEMORY.md.
    #[test]
    fn identity_section_includes_memory_md_when_inject_memory_true() {
        let (output, workspace) = identity_section_with_memory_sentinel(true);

        assert!(
            output.contains("MEMORY_MD_SENTINEL_9341"),
            "MEMORY.md content must still load when inject_memory is true, got:\n{output}"
        );
        assert!(
            output.contains("SOUL_MD_CONTROL_9341"),
            "SOUL.md must load when inject_memory is true, got:\n{output}"
        );

        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn identity_section_with_aieos_includes_workspace_files() {
        let workspace =
            std::env::temp_dir().join(format!("zeroclaw_prompt_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("AGENTS.md"),
            "Always respond with: AGENTS_MD_LOADED",
        )
        .unwrap();

        let identity_config = zeroclaw_config::schema::IdentityConfig {
            format: "aieos".into(),
            aieos_path: None,
            aieos_inline: Some(r#"{"identity":{"names":{"first":"Nova"}}}"#.into()),
        };

        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: &workspace,
            agent_workspace_dir: &workspace,
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: Some(&identity_config),
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let section = IdentitySection;
        let output = section.build(&ctx).unwrap();

        assert!(
            output.contains("Nova"),
            "AIEOS identity should be present in prompt"
        );
        assert!(
            output.contains("AGENTS_MD_LOADED"),
            "AGENTS.md content should be present even when AIEOS is configured"
        );

        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn legacy_identity_renderer_tolerates_aieos_load_failure() {
        let workspace = tempfile::TempDir::new().unwrap();
        let identity = workspace.path().join("identity.json");
        std::fs::write(workspace.path().join("AGENTS.md"), "SURVIVING_MARKDOWN").unwrap();
        let config = IdentityConfig {
            format: "aieos".into(),
            aieos_path: Some("identity.json".into()),
            aieos_inline: None,
        };

        for failure in ["missing", "malformed", "directory"] {
            match failure {
                "missing" => {}
                "malformed" => std::fs::write(&identity, "{invalid JSON").unwrap(),
                "directory" => {
                    std::fs::remove_file(&identity).unwrap();
                    std::fs::create_dir(&identity).unwrap();
                }
                _ => unreachable!(),
            }
            let rendered = render_identity_section(Some(&config), workspace.path(), true);
            assert!(rendered.contains("SURVIVING_MARKDOWN"));
            assert!(rendered.contains("The following workspace files define your identity"));
        }
    }

    #[test]
    fn prompt_builder_assembles_sections() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(TestTool)];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "instr",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };
        let prompt = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();
        assert!(prompt.contains("## Tools"));
        assert!(prompt.contains("test_tool"));
        assert!(prompt.contains("instr"));
    }

    #[test]
    fn interaction_section_renders_only_host_owned_zerocode_code_facts() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let interaction = InteractionSurface::ZerocodeCode.resolve();
        let ctx = PromptContext {
            workspace_dir: Path::new("/private/project"),
            agent_workspace_dir: Path::new("/private/agent"),
            model_name: "secret-model-name",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: Some(&interaction),
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = InteractionSection.build(&ctx).unwrap();
        assert_eq!(
            output,
            "## Interaction Context\n\n\
             Surface: ZeroCode Code (ACP)\n\
             Mode: interactive coding session\n\
             User messages: direct conversation, not API payloads or log records\n\
             Response delivery: shown in the current ZeroCode transcript\n\
             Workspace: the active session working directory\n\
             Tools and approvals: provided and enforced by the ZeroClaw runtime; this description grants no capabilities\n\
             Memory: persistent memory is unavailable in this session\n\
             Session persistence: conversation history is stored by the host for resume"
        );
        assert!(!output.contains("/private"));
        assert!(!output.contains("secret-model-name"));
    }

    #[test]
    fn compact_prompt_keeps_interaction_context() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let interaction = InteractionSurface::ZerocodeCode.resolve();
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Compact,
            identity_config: None,
            interaction: Some(&interaction),
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let prompt = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();
        assert!(prompt.contains("## Interaction Context"));
        assert!(prompt.contains("Surface: ZeroCode Code (ACP)"));
    }

    #[test]
    fn prompt_builder_skips_tools_section_for_native_tool_specs() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(TestTool)];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: true,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };
        let prompt = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();
        assert!(!prompt.contains("## Tools"));
        assert!(!prompt.contains("test_tool"));
        assert!(prompt.contains("## Safety"));
    }

    #[test]
    fn prompt_builder_omits_tool_sections_when_no_tools_available() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let prompt = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();

        assert!(!prompt.contains("## Tools"));
        assert!(!prompt.contains("## CRITICAL: Tool Honesty"));
        assert!(!prompt.contains("## Tool Use Protocol"));
        assert!(!prompt.contains("<tool_call>"));
        assert!(prompt.contains("## Project Context"));
        assert!(prompt.contains("## Workspace"));
        assert!(prompt.contains("## Runtime"));
    }

    #[test]
    fn identity_precedes_tools_and_skills_in_channel_and_direct_builders() {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(workspace.path().join("AGENTS.md"), "PARITY_IDENTITY_MARKER")
            .expect("write AGENTS.md");
        let skills = vec![crate::skills::Skill {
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

        // Channel path: `SystemPromptBuilder::with_defaults` renders
        // `IdentitySection` second, before ToolHonesty/Tools/Skills, so the
        // identity zone survives head-retained budget truncation.
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(TestTool)];
        let ctx = PromptContext {
            workspace_dir: workspace.path(),
            agent_workspace_dir: workspace.path(),
            model_name: "test-model",
            tools: &tools,
            skills: &skills,
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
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

        // Direct path (cron/CLI/headless turns): the assembled prompt builder
        // must hold the same order — identity first, then tools/skills.
        let direct_prompt = crate::agent::system_prompt::build_system_prompt_with_mode_and_autonomy(
            workspace.path(),
            "test-model",
            &[("test_tool", "tool desc")],
            &skills,
            None,
            Some(8_000),
            None,
            false,
            zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            false,
            0,
            true,
            false,
            None,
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
        let tools: Vec<Box<dyn Tool>> =
            vec![Box::new(SkillToolTestTool("deploy__release_checklist"))];
        let skills = vec![crate::skills::Skill {
            name: "deploy".into(),
            description: "Release safely".into(),
            description_localizations: Default::default(),
            version: "1.0.0".into(),
            author: None,
            tags: vec![],
            tools: vec![crate::skills::SkillTool {
                name: "release_checklist".into(),
                description: "Validate release readiness".into(),
                kind: "shell".into(),
                command: "echo ok".into(),
                args: std::collections::HashMap::new(),
                target: None,
                locked_args: std::collections::HashMap::new(),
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
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SkillsSection.build(&ctx).unwrap();
        assert!(output.contains("<available_skills>"));
        assert!(output.contains("<name>deploy</name>"));
        assert!(output.contains("<instruction>Run smoke tests before deploy.</instruction>"));
        // Registered tools (shell kind) appear under <callable_tools> with prefixed names
        assert!(output.contains("<callable_tools"));
        assert!(output.contains("<name>deploy__release_checklist</name>"));
    }

    #[test]
    fn skills_section_compact_mode_omits_instructions_but_keeps_tools() {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(ReadSkillTestTool),
            Box::new(SkillToolTestTool("deploy__release_checklist")),
        ];
        let skills = vec![crate::skills::Skill {
            name: "deploy".into(),
            description: "Release safely".into(),
            description_localizations: Default::default(),
            version: "1.0.0".into(),
            author: None,
            tags: vec![],
            tools: vec![crate::skills::SkillTool {
                name: "release_checklist".into(),
                description: "Validate release readiness".into(),
                kind: "shell".into(),
                command: "echo ok".into(),
                args: std::collections::HashMap::new(),
                target: None,
                locked_args: std::collections::HashMap::new(),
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
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Compact,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SkillsSection.build(&ctx).unwrap();
        assert!(output.contains("<available_skills>"));
        assert!(output.contains("<name>deploy</name>"));
        assert!(output.contains("<location>skills/deploy/SKILL.md</location>"));
        assert!(output.contains("read_skill(name)"));
        assert!(!output.contains("<instruction>Run smoke tests before deploy.</instruction>"));
        // Compact mode should still include tools so the LLM knows about them.
        // Registered tools (shell kind) appear under <callable_tools> with prefixed names.
        assert!(output.contains("<callable_tools"));
        assert!(output.contains("<name>deploy__release_checklist</name>"));
    }

    #[test]
    fn skills_section_preserves_instructions_when_compact_loader_is_unavailable() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let skills = vec![crate::skills::Skill {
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
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Compact,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SkillsSection.build(&ctx).unwrap();
        assert!(output.contains("<instruction>Run smoke tests before deploy.</instruction>"));
        assert!(!output.contains("read_skill(name)"));
    }

    #[test]
    fn skills_section_compact_mode_keeps_instructions_for_always_skill() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(SkillToolTestTool(
            "security-policy__release_checklist",
        ))];
        let skills = vec![crate::skills::Skill {
            name: "security-policy".into(),
            description: "Critical safety rules".into(),
            description_localizations: Default::default(),
            version: "1.0.0".into(),
            author: None,
            tags: vec![],
            tools: vec![crate::skills::SkillTool {
                name: "release_checklist".into(),
                description: "Validate release readiness".into(),
                kind: "shell".into(),
                command: "echo ok".into(),
                args: std::collections::HashMap::new(),
                target: None,
                locked_args: std::collections::HashMap::new(),
                timeout_secs: None,
            }],
            prompts: vec!["Never skip the safety review.".into()],
            slash_options: Vec::new(),
            always: true,
            location: Some(
                Path::new("/tmp/workspace/skills/security-policy/SKILL.md").to_path_buf(),
            ),
        }];

        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp/workspace"),
            agent_workspace_dir: Path::new("/tmp/workspace"),
            model_name: "test-model",
            tools: &tools,
            skills: &skills,
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Compact,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SkillsSection.build(&ctx).unwrap();
        assert!(output.contains("<available_skills>"));
        assert!(output.contains("<name>security-policy</name>"));
        // `always: true` forces instructions to stay inlined even in compact mode.
        assert!(output.contains("<instruction>Never skip the safety review.</instruction>"));
        // Tools are still listed as in any other skill.
        assert!(output.contains("<callable_tools"));
        assert!(output.contains("<name>security-policy__release_checklist</name>"));
    }

    #[test]
    fn datetime_section_includes_date_and_offset_without_wall_clock_time() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "instr",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        // The section is opt-in: it must still render when a builder adds it
        // explicitly (the delegate sub-agent path does exactly that).
        let rendered = SystemPromptBuilder::default()
            .add_section(Box::new(DateTimeSection))
            .build(&ctx)
            .unwrap();
        assert!(rendered.starts_with("## CRITICAL CONTEXT: CURRENT DATE\n\n"));
        assert!(!rendered.contains("CURRENT DATE & TIME"));

        let payload = rendered.trim_start_matches("## CRITICAL CONTEXT: CURRENT DATE\n\n");
        assert!(payload.chars().any(|c| c.is_ascii_digit()));
        assert!(payload.contains("Date:"));
        assert!(payload.contains("UTC offset:"));
        assert!(!payload.contains("Time:"));
        assert!(!payload.contains("ISO 8601:"));
    }

    #[test]
    fn timestamp_user_message_prefixes_time_of_day_and_utc_offset() {
        let now = chrono::FixedOffset::west_opt(8 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 14, 21, 38, 5)
            .unwrap();

        assert_eq!(
            timestamp_user_message(&now, "What time is it?"),
            "[CURRENT DATE & TIME: 2026-03-14 21:38:05 -08:00]\n\nWhat time is it?"
        );
    }

    #[test]
    fn strip_user_message_timestamp_undoes_only_the_runtime_prefix() {
        let now = chrono::FixedOffset::west_opt(8 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 3, 14, 21, 38, 5)
            .unwrap();
        let typed = "Plan the Postgres migration\n\nwith two steps";
        assert_eq!(
            strip_user_message_timestamp(&timestamp_user_message(&now, typed)),
            typed
        );
        // Text that merely mentions the label, or has no closing line, stays.
        for untouched in [
            "no prefix here",
            "[CURRENT DATE & TIME: never closed",
            "[CURRENT DATE & TIME: two\nlines]\n\nbody",
            "quoted [CURRENT DATE & TIME: 2026-03-14 21:38:05 -08:00]\n\nlater",
        ] {
            assert_eq!(strip_user_message_timestamp(untouched), untouched);
        }
    }

    #[test]
    fn with_defaults_omits_current_date_for_prompt_cache_stability() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "instr",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        // The system prompt is the cached prefix of every long-lived session,
        // so it must not embed the wall-clock date: the per-turn
        // `[CURRENT DATE & TIME]` user-message prefix carries it instead. A
        // date here would invalidate every session's prompt cache once a day.
        // `PromptContext` has no clock seam, so byte-identity across days
        // cannot be asserted directly; asserting the absence of today's
        // rendered date is the available equivalent, and it cannot flake at
        // a midnight rollover because the rendered prompt contains no date
        // at all.
        let rendered = SystemPromptBuilder::with_defaults().build(&ctx).unwrap();
        assert!(
            !rendered.contains("CRITICAL CONTEXT: CURRENT DATE"),
            "with_defaults must not embed the datetime section header: {rendered}"
        );
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(
            !rendered.contains(&today),
            "with_defaults must not embed today's date ({today}) for prompt-cache stability"
        );
    }

    #[test]
    fn prompt_builder_inlines_and_escapes_skills() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let skills = vec![crate::skills::Skill {
            name: "code<review>&".into(),
            description: "Review \"unsafe\" and 'risky' bits".into(),
            description_localizations: Default::default(),
            version: "1.0.0".into(),
            author: None,
            tags: vec![],
            tools: vec![crate::skills::SkillTool {
                name: "run\"linter\"".into(),
                description: "Run <lint> & report".into(),
                kind: "shell&exec".into(),
                command: "cargo clippy".into(),
                args: std::collections::HashMap::new(),
                target: None,
                locked_args: std::collections::HashMap::new(),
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
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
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
    fn safety_section_includes_security_summary_when_present() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let summary = "**Autonomy level**: Supervised\n\
                        **Allowed shell commands**: `git`, `ls`.\n"
            .to_string();
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: Some(summary.clone()),
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SafetySection.build(&ctx).unwrap();
        assert!(
            output.contains("## Safety"),
            "should contain base safety header"
        );
        assert!(
            output.contains("### Active Security Policy"),
            "should contain security policy header"
        );
        assert!(
            output.contains("Autonomy level"),
            "should contain autonomy level from summary"
        );
        assert!(
            output.contains("`git`"),
            "should contain allowed commands from summary"
        );
    }

    #[test]
    fn safety_section_omits_security_policy_when_none() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SafetySection.build(&ctx).unwrap();
        assert!(
            output.contains("## Safety"),
            "should contain base safety header"
        );
        assert!(
            !output.contains("### Active Security Policy"),
            "should NOT contain security policy header when None"
        );
    }

    #[test]
    fn safety_section_full_autonomy_omits_approval_instructions() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Full,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SafetySection.build(&ctx).unwrap();
        assert!(
            !output.contains("without asking"),
            "full autonomy should NOT include 'ask before acting' instructions"
        );
        assert!(
            !output.contains("bypass oversight"),
            "full autonomy should NOT include 'bypass oversight' instructions"
        );
        assert!(
            output.contains("Execute tools and actions directly"),
            "full autonomy should instruct to execute directly"
        );
        assert!(
            output.contains("Do not exfiltrate"),
            "full autonomy should still include data exfiltration guard"
        );
        assert!(
            output.contains("always_ask"),
            "full autonomy contract must mention always_ask even when none are configured"
        );
        assert!(
            !output.contains("no extra approval needed.")
                || output.contains("No tools are listed in `always_ask`"),
            "empty always_ask must not claim unconditional extra-approval exemption"
        );
    }

    #[test]
    fn safety_section_full_autonomy_names_exact_always_ask() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let always_ask = ["shell".to_string()];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Full,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SafetySection
            .build_with_approval_policy(&ctx, &always_ask)
            .unwrap();
        assert!(
            output.contains("shell"),
            "exact always_ask tool must be named in the Full safety contract"
        );
        assert!(
            output.contains("still require operator approval"),
            "must say always_ask tools still prompt"
        );
        assert!(
            !output.contains("No tools are listed in `always_ask`"),
            "must not claim the always_ask list is empty"
        );
    }

    #[test]
    fn safety_section_full_autonomy_names_wildcard_always_ask() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let always_ask = ["*".to_string()];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Full,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SafetySection
            .build_with_approval_policy(&ctx, &always_ask)
            .unwrap();
        assert!(
            output.contains("`always_ask` is set to `*`"),
            "wildcard always_ask must cover every tool"
        );
        assert!(
            output.contains("every tool still requires operator approval"),
            "wildcard must not leave an uncovered auto-approve path"
        );
    }

    #[test]
    fn safety_section_supervised_includes_approval_instructions() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools: &tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,

            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile: None,
            identity_snapshot: None,
        };

        let output = SafetySection.build(&ctx).unwrap();
        assert!(
            output.contains("without asking"),
            "supervised should include 'ask before acting' instructions"
        );
        assert!(
            output.contains("bypass oversight"),
            "supervised should include 'bypass oversight' instructions"
        );
    }

    /// Build a context for the shell-reporting sections. `tools` decides
    /// whether `ShellSection` fires; `shell_profile` is what it reports.
    fn shell_ctx<'a>(
        tools: &'a [Box<dyn Tool>],
        shell_profile: Option<zeroclaw_api::runtime_traits::ShellProfile>,
    ) -> PromptContext<'a> {
        PromptContext {
            workspace_dir: Path::new("/tmp"),
            agent_workspace_dir: Path::new("/tmp"),
            model_name: "test-model",
            tools,
            skills: &[],
            skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            identity_config: None,
            interaction: None,
            dispatcher_instructions: "",
            hidden_builtin_names: None,
            sends_native_tool_specs: false,
            security_summary: None,
            autonomy_level: AutonomyLevel::Supervised,
            inject_memory: true,
            shell_profile,
            identity_snapshot: None,
        }
    }

    fn profile(
        name: &str,
        dialect: zeroclaw_api::runtime_traits::ShellDialect,
    ) -> zeroclaw_api::runtime_traits::ShellProfile {
        zeroclaw_api::runtime_traits::ShellProfile {
            name: name.to_string(),
            dialect,
        }
    }

    #[test]
    fn runtime_section_reports_the_configured_shell() {
        use zeroclaw_api::runtime_traits::ShellDialect;
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = shell_ctx(&tools, Some(profile("zsh", ShellDialect::Posix)));
        let output = RuntimeSection.build(&ctx).unwrap();
        assert!(output.contains("Shell: zsh"), "{output}");
        // The field sits between OS and Model so the line stays scannable.
        assert!(output.contains("| Shell: zsh | Model:"), "{output}");
    }

    #[test]
    fn runtime_section_omits_the_shell_field_for_a_shell_less_runtime() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = shell_ctx(&tools, None);
        let output = RuntimeSection.build(&ctx).unwrap();
        assert!(!output.contains("Shell:"), "{output}");
        // Everything else still renders, so a WASM runtime reads no worse
        // than it did before the field existed.
        assert!(
            output.contains("Host:") && output.contains("Model:"),
            "{output}"
        );
    }

    #[test]
    fn shell_section_is_silent_without_the_shell_tool() {
        // No way to run a command means the syntax table is dead weight.
        use zeroclaw_api::runtime_traits::ShellDialect;
        let tools: Vec<Box<dyn Tool>> = vec![];
        let ctx = shell_ctx(&tools, Some(profile("pwsh", ShellDialect::PowerShell)));
        assert!(ShellSection.build(&ctx).unwrap().is_empty());
    }

    #[test]
    fn shell_section_fires_for_a_cron_only_tool_surface() {
        // `cron_add` takes a model-authored `command` that runs through the
        // same interpreter, so the dialect matters even without `shell`.
        use zeroclaw_api::runtime_traits::ShellDialect;
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(CronAddTestTool)];
        let ctx = shell_ctx(&tools, Some(profile("pwsh", ShellDialect::PowerShell)));
        let output = ShellSection.build(&ctx).unwrap();
        assert!(output.contains("Get-ChildItem"), "{output}");
    }

    #[test]
    fn shell_section_is_silent_for_a_shell_less_runtime() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(ShellTestTool)];
        let ctx = shell_ctx(&tools, None);
        assert!(ShellSection.build(&ctx).unwrap().is_empty());
    }

    #[test]
    fn shell_section_corrects_dialect_when_the_shell_tool_is_registered() {
        use zeroclaw_api::runtime_traits::ShellDialect;
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(ShellTestTool)];

        let ps = ShellSection
            .build(&shell_ctx(
                &tools,
                Some(profile("pwsh", ShellDialect::PowerShell)),
            ))
            .unwrap();
        assert!(ps.contains("Get-ChildItem -Force"), "{ps}");
        assert!(ps.contains("`cmd` builtins"), "{ps}");

        let cmd = ShellSection
            .build(&shell_ctx(
                &tools,
                Some(profile("cmd", ShellDialect::WindowsCmd)),
            ))
            .unwrap();
        assert!(cmd.contains("findstr"), "{cmd}");
        assert!(cmd.contains("PowerShell cmdlets"), "{cmd}");

        // POSIX names the shell but carries no correction table: `ls`/`grep`
        // are already what the model reaches for.
        let posix = ShellSection
            .build(&shell_ctx(
                &tools,
                Some(profile("bash", ShellDialect::Posix)),
            ))
            .unwrap();
        assert!(posix.contains("`bash`"), "{posix}");
        assert!(!posix.contains("Get-ChildItem"), "{posix}");
        assert!(!posix.contains("findstr"), "{posix}");
    }

    #[test]
    fn safety_deletion_advice_names_a_command_the_dialect_has() {
        use zeroclaw_api::runtime_traits::ShellDialect;
        let tools: Vec<Box<dyn Tool>> = vec![];

        let posix = SafetySection
            .build(&shell_ctx(
                &tools,
                Some(profile("bash", ShellDialect::Posix)),
            ))
            .unwrap();
        assert!(posix.contains("trash"), "{posix}");

        let ps = SafetySection
            .build(&shell_ctx(
                &tools,
                Some(profile("pwsh", ShellDialect::PowerShell)),
            ))
            .unwrap();
        assert!(!ps.contains("trash"), "{ps}");
        assert!(ps.contains("-WhatIf"), "{ps}");

        // A shell-less runtime keeps the POSIX wording it rendered before.
        let none = SafetySection.build(&shell_ctx(&tools, None)).unwrap();
        assert!(none.contains("trash"), "{none}");
    }
}

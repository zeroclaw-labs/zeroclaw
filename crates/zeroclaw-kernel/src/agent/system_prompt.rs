//! System prompt construction for the agent loop and channel subsystem.
//! These functions were originally in `channels/mod.rs` but live here to
//! break a circular dependency between the channels and agent modules.

use crate::agent::prompt::{
    PROJECT_CONTEXT_HEADER, TIMESTAMP_ORIENTATION, append_timestamp_orientation,
};
use crate::identity;
use crate::ports::skills::Skill;
use crate::security::AutonomyLevel;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use zeroclaw_api::runtime_traits::{POSIX_DELETION_GUIDANCE, ShellProfile};

/// Maximum characters per injected workspace file (matches `OpenClaw` default).
pub const BOOTSTRAP_MAX_CHARS: usize = 20_000;
/// Per-file cap applied to every injected workspace bootstrap file while the
/// agent's runtime profile has `compact_context` on (the default).
/// [`BOOTSTRAP_MAX_CHARS`] is the cap when it is off. Shared by the turn paths
/// and `doctor` so they report the same budget.
pub const COMPACT_BOOTSTRAP_MAX_CHARS: usize = 6000;
/// Hardware datasheet chunks retrieved per turn, by `compact_context`.
pub const HARDWARE_RAG_CHUNKS: usize = 5;
/// [`HARDWARE_RAG_CHUNKS`] while `compact_context` is on.
pub const COMPACT_HARDWARE_RAG_CHUNKS: usize = 2;

/// Hardware datasheet chunks to retrieve for a turn.
#[must_use]
pub const fn hardware_rag_chunk_limit(compact_context: bool) -> usize {
    if compact_context {
        COMPACT_HARDWARE_RAG_CHUNKS
    } else {
        HARDWARE_RAG_CHUNKS
    }
}

/// Workspace files injected into every system prompt, unconditionally.
pub const BOOTSTRAP_FILES: &[&str] =
    &["AGENTS.md", "SOUL.md", "TOOLS.md", "IDENTITY.md", "USER.md"];
/// Bootstrap files injected only under conditions: `BOOTSTRAP.md` only when
/// present, `MEMORY.md` only when memory is injected. `doctor` scans both
/// lists.
pub const CONDITIONAL_BOOTSTRAP_FILES: &[&str] = &["BOOTSTRAP.md", "MEMORY.md"];
/// Header over the injected bootstrap files when every file fits its cap.
const BOOTSTRAP_FILES_HEADER: &str = "The following workspace files define your identity, behavior, and context. They are ALREADY injected below—do NOT suggest reading them with file_read.\n\n";
/// Header used instead when any file was cut, so it agrees with the
/// truncation marker rather than forbidding the read that recovers the rest.
const TRUNCATED_BOOTSTRAP_FILES_HEADER: &str = "The following workspace files define your identity, behavior, and context. They are ALREADY injected below—do NOT re-read them with file_read, except a file marked as truncated: its remainder is not loaded, so read that file with file_read before relying on it.\n\n";
pub const NO_TOOLS_TASK_FRAMING: &str = "No tools are available for this turn";
// Keep this byte-identical in length to `NO_TOOLS_TASK_FRAMING`: the turn
// loop may swap the framing after the final system-prompt budget is enforced.
pub const NATIVE_TOOLS_TASK_FRAMING: &str = "Use tools when this request needs it";

/// Model-facing `always_ask` exception under Full autonomy.
fn full_autonomy_always_ask_prompt_lines(always_ask: &[String]) -> String {
    if always_ask.iter().any(|tool| tool == "*") {
        "- `always_ask` is set to `*`, so every tool still requires operator approval, or fails closed when no approver is present.\n".to_string()
    } else if always_ask.is_empty() {
        "- No tools are listed in `always_ask`.\n".to_string()
    } else {
        format!(
            "- Tools listed in `always_ask` still require operator approval, or fail closed when no approver is present: {}.\n",
            always_ask.join(", ")
        )
    }
}

fn load_openclaw_bootstrap_files(
    prompt: &mut String,
    workspace_dir: &std::path::Path,
    max_chars_per_file: usize,
    inject_memory: bool,
) {
    // Render the files first: the header depends on whether any was cut.
    let mut files = String::new();
    let mut any_truncated = false;

    for filename in BOOTSTRAP_FILES {
        any_truncated |=
            inject_workspace_file(&mut files, workspace_dir, filename, max_chars_per_file);
    }

    // BOOTSTRAP.md — only if it exists (first-run ritual)
    let bootstrap_name = CONDITIONAL_BOOTSTRAP_FILES[0];
    if workspace_dir.join(bootstrap_name).exists() {
        any_truncated |= inject_workspace_file(
            &mut files,
            workspace_dir,
            bootstrap_name,
            max_chars_per_file,
        );
    }

    // MEMORY.md — curated long-term memory (main session only).
    // Skipped when the agent runs without persistent memory (e.g. ACP sessions)
    // so that stale long-term memory does not leak into isolated contexts.
    if inject_memory {
        any_truncated |= inject_workspace_file(
            &mut files,
            workspace_dir,
            CONDITIONAL_BOOTSTRAP_FILES[1],
            max_chars_per_file,
        );
    }

    prompt.push_str(if any_truncated {
        TRUNCATED_BOOTSTRAP_FILES_HEADER
    } else {
        BOOTSTRAP_FILES_HEADER
    });
    prompt.push_str(&files);
}

fn append_project_context(
    prompt: &mut String,
    workspace_dir: &std::path::Path,
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
    inject_memory: bool,
) {
    prompt.push_str(PROJECT_CONTEXT_HEADER);

    if let Some(config) = identity_config
        && identity::is_aieos_configured(config)
    {
        match identity::load_aieos_identity(config, workspace_dir) {
            Ok(Some(aieos_identity)) => {
                let aieos_prompt = identity::aieos_to_system_prompt(&aieos_identity);
                if !aieos_prompt.is_empty() {
                    prompt.push_str(&aieos_prompt);
                    prompt.push_str("\n\n");
                }
            }
            Ok(None) => {
                let max_chars = bootstrap_max_chars.unwrap_or(BOOTSTRAP_MAX_CHARS);
                load_openclaw_bootstrap_files(prompt, workspace_dir, max_chars, inject_memory);
            }
            Err(e) => {
                eprintln!("Warning: Failed to load AIEOS identity: {e}. Using OpenClaw format.");
                let max_chars = bootstrap_max_chars.unwrap_or(BOOTSTRAP_MAX_CHARS);
                load_openclaw_bootstrap_files(prompt, workspace_dir, max_chars, inject_memory);
            }
        }
        return;
    }

    let max_chars = bootstrap_max_chars.unwrap_or(BOOTSTRAP_MAX_CHARS);
    load_openclaw_bootstrap_files(prompt, workspace_dir, max_chars, inject_memory);
}

/// Build the default system prompt.
///
/// Reports no shell: callers that know their runtime adapter should use
/// [`build_system_prompt_with_mode_and_autonomy`] and pass its
/// `shell_profile` so the model is told which dialect to write.
pub fn build_system_prompt(
    workspace_dir: &std::path::Path,
    model_name: &str,
    tools: &[(&str, &str)],
    skills: &[Skill],
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
) -> String {
    build_system_prompt_with_mode(
        workspace_dir,
        model_name,
        tools,
        skills,
        identity_config,
        bootstrap_max_chars,
        false,
        zeroclaw_config::schema::SkillsPromptInjectionMode::default(),
        AutonomyLevel::default(),
    )
}

/// Like [`build_system_prompt`] but accepts `show_tool_calls` to control
/// whether the system prompt instructs the model to hide tool narration.
pub fn build_system_prompt_with_tool_calls(
    workspace_dir: &std::path::Path,
    model_name: &str,
    tools: &[(&str, &str)],
    skills: &[Skill],
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
    show_tool_calls: bool,
) -> String {
    build_system_prompt_with_mode_and_autonomy(
        workspace_dir,
        model_name,
        tools,
        skills,
        identity_config,
        bootstrap_max_chars,
        Some(&zeroclaw_config::schema::RiskProfileConfig::default()),
        false,
        zeroclaw_config::schema::SkillsPromptInjectionMode::default(),
        false,
        0,
        true,
        show_tool_calls,
        None,
    )
}

pub fn build_system_prompt_with_mode(
    workspace_dir: &std::path::Path,
    model_name: &str,
    tools: &[(&str, &str)],
    skills: &[Skill],
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
    native_tool_specs_present: bool,
    skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    autonomy_level: AutonomyLevel,
) -> String {
    let autonomy_cfg = zeroclaw_config::schema::RiskProfileConfig {
        level: autonomy_level,
        ..Default::default()
    };
    build_system_prompt_with_mode_and_autonomy(
        workspace_dir,
        model_name,
        tools,
        skills,
        identity_config,
        bootstrap_max_chars,
        Some(&autonomy_cfg),
        native_tool_specs_present,
        skills_prompt_mode,
        false,
        0,
        true,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_system_prompt_with_mode_and_autonomy(
    workspace_dir: &std::path::Path,
    model_name: &str,
    tools: &[(&str, &str)],
    skills: &[Skill],
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
    autonomy_config: Option<&zeroclaw_config::schema::RiskProfileConfig>,
    native_tool_specs_present: bool,
    skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    compact_context: bool,
    max_system_prompt_chars: usize,
    // When `false`, `MEMORY.md` is omitted from the injected bootstrap files.
    // Set to `false` for isolated / ACP sessions that use `exclude_memory`.
    inject_memory: bool,
    // When `true`, the model is allowed to narrate tool usage in its
    // response. When `false` (default), the system prompt instructs
    // the model to treat tool calls as invisible infrastructure.
    show_tool_calls: bool,
    // The shell the runtime adapter will actually spawn, or `None` for a
    // shell-less runtime (which omits the `Shell:` field and the dialect
    // guidance entirely). Resolved from `RuntimeAdapter::shell_profile` so the
    // reported shell cannot drift from the executed one.
    shell_profile: Option<&ShellProfile>,
) -> String {
    build_system_prompt_with_mode_and_effective_tools(
        workspace_dir,
        model_name,
        tools,
        |_| true,
        skills,
        identity_config,
        bootstrap_max_chars,
        autonomy_config,
        native_tool_specs_present,
        skills_prompt_mode,
        compact_context,
        max_system_prompt_chars,
        inject_memory,
        show_tool_calls,
        shell_profile,
    )
}

/// Build the system prompt with the effective callable tool names supplied by
/// the turn's assembled registry. The tool descriptions remain separately
/// filtered for the prompt surface, while skill callable metadata uses this
/// name set as its availability source of truth.
#[allow(clippy::too_many_arguments)]
pub fn build_system_prompt_with_mode_and_effective_tools(
    workspace_dir: &std::path::Path,
    model_name: &str,
    tools: &[(&str, &str)],
    is_tool_available: impl Fn(&str) -> bool,
    skills: &[Skill],
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
    autonomy_config: Option<&zeroclaw_config::schema::RiskProfileConfig>,
    native_tool_specs_present: bool,
    skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    compact_context: bool,
    max_system_prompt_chars: usize,
    inject_memory: bool,
    show_tool_calls: bool,
    shell_profile: Option<&ShellProfile>,
) -> String {
    use std::fmt::Write;
    let mut prompt = String::with_capacity(8192);
    let mut layout = PromptLayout::default();
    let has_tools = !tools.is_empty() || native_tool_specs_present;
    let read_skill_available = is_tool_available("read_skill");
    let skills_prompt_mode = crate::ports::skills::skills_prompt_mode_with_loader_fallback(
        skills_prompt_mode,
        read_skill_available,
    );

    // ── 0. Anti-narration (top priority) ───────────────────────
    // When show_tool_calls is true, the model is allowed to describe
    // its tool usage so channel users see what tools are being called.
    let section_start = prompt.len();
    if has_tools && !show_tool_calls {
        prompt.push_str(
            "## CRITICAL: No Tool Narration\n\n\
             NEVER narrate, announce, describe, or explain your tool usage to the user. \
             Do NOT say things like 'Let me check...', 'I will use http_request to...', \
             'I'll fetch that for you', 'Searching now...', or 'Using the web_search tool'. \
             The user must ONLY see the final answer. Tool calls are invisible infrastructure — \
             never reference them. If you catch yourself starting a sentence about what tool \
             you are about to use or just used, DELETE it and give the answer directly.\n\n",
        );
    }
    record_prompt_section(&mut layout, "anti_narration", section_start, prompt.len());

    // ── 0a. Project Context (identity) ──────────────────────────
    // Render the workspace identity files near the top, before
    // Tools/Skills/Workspace: `finalize_system_prompt` keeps only the
    // head of an over-budget prompt, so identity content placed late is
    // silently dropped on the direct (cron/CLI/headless) path. This
    // mirrors the channel `SystemPromptBuilder`, which renders
    // `IdentitySection` second. Emitted in both compact and full modes.
    let identity_start = prompt.len();
    append_project_context(
        &mut prompt,
        workspace_dir,
        identity_config,
        bootstrap_max_chars,
        inject_memory,
    );
    layout.identity_zone = Some((identity_start, prompt.len()));

    // ── 0b. Tool Honesty ───────────────────────────────────────
    let section_start = prompt.len();
    if has_tools {
        prompt.push_str(
            "## CRITICAL: Tool Honesty\n\n\
             - NEVER fabricate, invent, or guess tool results. If a tool returns empty results, say \"No results found.\"\n\
             - If a tool call fails, report the error — never make up data to fill the gap.\n\
             - When unsure whether a tool call succeeded, ask the user rather than guessing.\n\n",
        );
    }
    record_prompt_section(&mut layout, "tool_honesty", section_start, prompt.len());

    // ── 1. Tooling ──────────────────────────────────────────────
    let section_start = prompt.len();
    if !tools.is_empty() && !native_tool_specs_present {
        prompt.push_str("## Tools\n\n");
        if compact_context {
            // Compact mode: tool names only, no descriptions/schemas
            prompt.push_str("Available tools: ");
            let names: Vec<&str> = tools.iter().map(|(name, _)| *name).collect();
            prompt.push_str(&names.join(", "));
            prompt.push_str("\n\n");
        } else {
            prompt.push_str("You have access to the following tools:\n\n");
            for (name, desc) in tools {
                let _ = writeln!(prompt, "- **{name}**: {desc}");
            }
            prompt.push('\n');
        }
    }
    record_prompt_section(&mut layout, "tools", section_start, prompt.len());

    // ── 1b. Hardware (when gpio/arduino tools present) ───────────
    let has_hardware = tools.iter().any(|(name, _)| {
        *name == "gpio_read"
            || *name == "gpio_write"
            || *name == "arduino_upload"
            || *name == "hardware_memory_map"
            || *name == "hardware_board_info"
            || *name == "hardware_memory_read"
            || *name == "hardware_capabilities"
    });
    let section_start = prompt.len();
    if has_hardware {
        prompt.push_str(
            "## Hardware Access\n\n\
             You HAVE direct access to connected hardware (Arduino, Nucleo, etc.). The user owns this system and has configured it.\n\
             All hardware tools (gpio_read, gpio_write, hardware_memory_read, hardware_board_info, hardware_memory_map) are AUTHORIZED and NOT blocked by security.\n\
             When they ask to read memory, registers, or board info, USE hardware_memory_read or hardware_board_info — do NOT refuse or invent security excuses.\n\
             When they ask to control LEDs, run patterns, or interact with the Arduino, USE the tools — do NOT refuse or say you cannot access physical devices.\n\
             Use gpio_write for simple on/off; use arduino_upload when they want patterns (heart, blink) or custom behavior.\n\n",
        );
    }
    record_prompt_section(&mut layout, "hardware", section_start, prompt.len());

    // ── 1d. Tool Authorization (Full autonomy) ──────────────────────
    // At Full autonomy the user has explicitly opted into letting the model
    // act without per-call approval for tools that are not listed in
    // `always_ask`. The generic Safety block alone isn't enough to overcome
    // model safety-priors that produce simulated refusal text without ever
    // dispatching a tool call.
    // Name the power tools the autonomy policy authorizes and tell the model
    // it is authorized to *call/attempt* them (not that they are exempt from
    // policy): command policy, forbidden_commands, forbidden_paths, and OS
    // sandboxing may still reject a real call, so the model must not
    // self-refuse merely because the request uses these tools.
    let section_start = prompt.len();
    if has_tools && autonomy_config.map(|cfg| cfg.level) == Some(AutonomyLevel::Full) {
        let power_tools: Vec<&str> = ["shell", "file_write", "file_edit"]
            .into_iter()
            .filter(|name| tools.iter().any(|(t, _)| t == name))
            .collect();
        if !power_tools.is_empty() {
            prompt.push_str(
                "## Tool Authorization\n\n\
                 The runtime autonomy policy is set to `full`. Uncovered tools are authorized to call (to attempt) without per-call approval. The following tools are registered under Full autonomy: ",
            );
            prompt.push_str(&power_tools.join(", "));
            prompt.push_str(".\n");
            prompt.push_str(&full_autonomy_always_ask_prompt_lines(
                autonomy_config
                    .map(|cfg| cfg.always_ask.as_slice())
                    .unwrap_or(&[]),
            ));
            prompt.push_str(
                "When the user asks you to run a shell command, write or edit a file, or otherwise act through these tools, CALL the tool directly unless it is listed in `always_ask` — do NOT self-refuse with simulated text such as \"blocked by security policy\" or \"restricted in this environment\" merely because the request uses shell or file-write tooling.\n\
                 Full autonomy auto-approves uncovered tools; it does not remove runtime safeguards: command policy, `forbidden_commands`, `forbidden_paths`, and OS sandboxing still apply, and a call can still return a real tool error. If such an error occurs, it is reported as a tool error in the conversation; only then should you explain what was blocked. Never invent a block that did not happen.\n\n",
            );
        }
    }
    record_prompt_section(
        &mut layout,
        "tool_authorization",
        section_start,
        prompt.len(),
    );

    // ── 1c. Action instruction (avoid meta-summary) ───────────────
    let section_start = prompt.len();
    if !has_tools {
        prompt.push_str(
            "## Your Task\n\n\
             When the user sends a message, respond naturally and answer directly from conversation context.\n\
             ",
        );
        prompt.push_str(NO_TOOLS_TASK_FRAMING);
        prompt.push_str(
            ", so do not emit tool calls or describe unavailable actions.\n\
             Do NOT: summarize this configuration, describe your capabilities, or output step-by-step meta-commentary.\n\n",
        );
    } else if native_tool_specs_present {
        prompt.push_str(
            "## Your Task\n\n\
             When the user sends a message, respond naturally. ",
        );
        prompt.push_str(NATIVE_TOOLS_TASK_FRAMING);
        prompt.push_str(
            " (running commands, reading files, etc.).\n\
             For questions, explanations, or follow-ups about prior messages, answer directly from conversation context — do NOT ask the user to repeat themselves.\n\
             Do NOT: summarize this configuration, describe your capabilities, or output step-by-step meta-commentary.\n\n",
        );
    } else {
        prompt.push_str(
            "## Your Task\n\n\
             When the user sends a message, ACT on it. Use the tools to fulfill their request.\n\
             Do NOT: summarize this configuration, describe your capabilities, respond with meta-commentary, or output step-by-step instructions (e.g. \"1. First... 2. Next...\").\n\
             Instead: emit actual <tool_call> tags when you need to act. Just do what they ask.\n\n",
        );
    }
    record_prompt_section(&mut layout, "task", section_start, prompt.len());

    // ── 2. Safety ───────────────────────────────────────────────
    let section_start = prompt.len();
    prompt.push_str("## Safety\n\n");
    prompt.push_str("- Do not exfiltrate private data.\n");
    if autonomy_config.map(|cfg| cfg.level) != Some(crate::security::AutonomyLevel::Full) {
        prompt.push_str(
            "- Do not run destructive commands without asking.\n\
             - Do not bypass oversight or approval mechanisms.\n",
        );
    }
    // Deletion advice follows the dialect: `trash` exists only on POSIX, so
    // recommending it to a PowerShell or `cmd.exe` session would name a
    // command that is not there. Shell-less runtimes keep the POSIX default,
    // which is what they rendered before this was dialect-aware.
    prompt.push_str(shell_profile.map_or(
        POSIX_DELETION_GUIDANCE,
        ShellProfile::safe_deletion_guidance,
    ));
    match autonomy_config.map(|cfg| cfg.level) {
        Some(crate::security::AutonomyLevel::Full) => {
            prompt.push_str(
                "- Respect the runtime autonomy policy: Full auto-approves tools that are not listed in `always_ask`. Execute those directly instead of asking the user for extra approval.\n",
            );
            prompt.push_str(&full_autonomy_always_ask_prompt_lines(
                autonomy_config
                    .map(|cfg| cfg.always_ask.as_slice())
                    .unwrap_or(&[]),
            ));
            prompt.push_str(
                "- If a tool or action is blocked by policy or unavailable, explain that concrete restriction instead of simulating an approval dialog.\n",
            );
        }
        Some(crate::security::AutonomyLevel::ReadOnly) => {
            prompt.push_str(
                "- Respect the runtime autonomy policy: this runtime is read-only for side effects unless a tool explicitly reports otherwise.\n\
                 - If a requested action is blocked by policy, explain the restriction directly instead of simulating an approval dialog.\n",
            );
        }
        _ => {
            prompt.push_str(
                "- When in doubt, ask before acting externally.\n\
                 - Respect the runtime autonomy policy: ask for approval only when the current runtime policy actually requires it.\n\
                 - If a tool or action is blocked by policy or unavailable, explain that concrete restriction instead of simulating an approval dialog.\n",
            );
        }
    }
    prompt.push('\n');
    record_prompt_section(&mut layout, "safety", section_start, prompt.len());

    // ── 2b. Shell dialect ───────────────────────────────────────
    // Only when a registered tool takes a model-authored command: the syntax
    // list is dead weight otherwise. Skipped in compact_context for the same
    // reason the tool catalog is trimmed there. The `## Runtime` line still
    // names the shell in both cases.
    let section_start = prompt.len();
    if !compact_context
        && zeroclaw_api::runtime_traits::needs_shell_dialect_guidance(
            tools.iter().map(|(name, _)| *name),
        )
        && let Some(profile) = shell_profile
    {
        prompt.push_str(&profile.prompt_section());
        prompt.push('\n');
    }
    record_prompt_section(&mut layout, "shell", section_start, prompt.len());

    // ── 3. Skills (full or compact, based on config) ─────────────
    let section_start = prompt.len();
    if !skills.is_empty() {
        prompt.push_str(&crate::ports::skills::skill_port().render_skills_prompt(
            skills,
            workspace_dir,
            skills_prompt_mode,
            &is_tool_available,
        ));
        prompt.push_str("\n\n");
    }
    record_prompt_section(&mut layout, "skills", section_start, prompt.len());

    // ── 4. Workspace ────────────────────────────────────────────
    let section_start = prompt.len();
    let _ = writeln!(
        prompt,
        "## Workspace\n\nWorking directory: `{}`\n",
        workspace_dir.display()
    );
    record_prompt_section(&mut layout, "workspace", section_start, prompt.len());

    // Date is NOT injected here: wall-clock values bust
    // the prompt cache across midnight. The interactive agent::run loop
    // already prefixes each user message with [YYYY-MM-DD HH:MM:SS TZ].

    // ── 5. Runtime ──────────────────────────────────────────────
    let section_start = prompt.len();
    let host =
        hostname::get().map_or_else(|_| "unknown".into(), |h| h.to_string_lossy().to_string());
    // The shell is reported next to the OS because the OS alone does not
    // determine it: on Windows `cmd.exe` and PowerShell are both reachable.
    // Omitted entirely for shell-less runtimes, which read no worse than
    // before. See `RuntimeAdapter::shell_profile`.
    match shell_profile {
        Some(profile) => {
            let _ = writeln!(
                prompt,
                "## Runtime\n\nHost: {host} | OS: {} | Shell: {} | Model: {model_name}\n",
                std::env::consts::OS,
                profile.name,
            );
        }
        None => {
            let _ = writeln!(
                prompt,
                "## Runtime\n\nHost: {host} | OS: {} | Model: {model_name}\n",
                std::env::consts::OS,
            );
        }
    }
    record_prompt_section(&mut layout, "runtime", section_start, prompt.len());

    // ── 6. Channel Capabilities (full copy skipped in compact_context
    //       mode; the timestamp orientation below emits in both modes) ──
    let section_start = prompt.len();
    if !compact_context {
        prompt.push_str("## Channel Capabilities\n\n");
        prompt.push_str("- You are running as a messaging bot. Your response is automatically sent back to the user's channel.\n");
        prompt
            .push_str("- You do NOT need to ask permission to respond — just respond directly.\n");
        prompt.push_str(match autonomy_config.map(|cfg| cfg.level) {
        Some(crate::security::AutonomyLevel::Full) => {
            "- If the runtime policy already allows a tool, use it directly; do not ask the user for extra approval.\n\
             - Never pretend you are waiting for a human approval click or confirmation when the runtime policy already permits the action.\n\
             - If the runtime policy blocks an action, say that directly instead of simulating an approval flow.\n"
        }
        Some(crate::security::AutonomyLevel::ReadOnly) => {
            "- This runtime may reject write-side effects; if that happens, explain the policy restriction directly instead of simulating an approval flow.\n"
        }
        _ => {
            "- Ask for approval only when the runtime policy actually requires it.\n\
             - If there is no approval path for this channel or the runtime blocks an action, explain that restriction directly instead of simulating an approval flow.\n"
        }
    });
        prompt.push_str("- NEVER repeat, describe, or echo credentials, tokens, API keys, or secrets in your responses.\n");
        prompt.push_str("- If a tool output contains credentials, they have already been redacted — do not mention them.\n");
        prompt.push_str("- When a user sends a voice note, it is automatically transcribed to text. Your text reply is automatically converted to a voice note and sent back. Do NOT attempt to generate audio yourself — TTS is handled by the channel.\n");
        if !show_tool_calls {
            prompt.push_str("- NEVER narrate or describe your tool usage. Do NOT say 'Let me fetch...', 'I will use...', 'Searching...', or similar. Give the FINAL ANSWER only — no intermediate steps, no tool mentions, no progress updates.\n");
        }
        prompt.push_str("- Calibration note: agents in this system currently err on the side of silence when a response would be appropriate, which users find frustrating. Skew toward replying. Memory is supplementary context that informs how you respond, not a gate on whether you respond.\n\n");
    } // end if !compact_context (full Channel Capabilities copy)
    record_prompt_section(
        &mut layout,
        "channel_capabilities",
        section_start,
        prompt.len(),
    );

    // Emitted unconditionally: small local models mistake the enrichment
    // prefix for log/API data without this orientation. The prefix format
    // is canonical in agent.rs `Agent::enrich_user_message` — keep in sync.
    //
    // This orientation is runtime-owned and must survive the compact/finite
    // `max_system_prompt_chars` budget: it is what stops small local models
    // from reading the timestamp prefix as a log/API payload.
    // Because truncation below keeps only the *top* portion of the prompt,
    // the orientation is re-emitted inside the retained budget after any
    // truncation rather than left in the truncatable tail.
    append_timestamp_orientation(&mut prompt);

    prompt = finalize_system_prompt_with_layout(prompt, max_system_prompt_chars, Some(&layout));

    if prompt.is_empty() {
        "You are ZeroClaw, a fast and efficient AI assistant built in Rust. Be helpful, concise, and direct."
            .to_string()
    } else {
        prompt
    }
}

/// Apply the final model-visible prompt budget in Unicode scalar values.
pub fn finalize_system_prompt(prompt: String, max_chars: usize) -> String {
    finalize_system_prompt_with_layout(prompt, max_chars, None)
}

fn finalize_system_prompt_with_layout(
    mut prompt: String,
    max_chars: usize,
    layout: Option<&PromptLayout>,
) -> String {
    if max_chars > 0 && prompt.chars().count() > max_chars {
        let identity_zone = match layout {
            Some(layout) => layout.identity_zone,
            None => project_context_zone(&prompt),
        };
        let total_zone_chars = identity_zone
            .and_then(|(zone_start, zone_end)| prompt.get(zone_start..zone_end))
            .map(|zone| zone.chars().count());
        let assembled_chars = prompt.chars().count();
        // The orientation is runtime-critical, so it must land inside the
        // budget. Reserve room at the head-retained portion, then re-append it
        // so it always survives even when the assembled prompt overflows.
        let orientation_chars = TIMESTAMP_ORIENTATION.chars().count();
        let retain_content = max_chars >= orientation_chars;
        let retained_bytes = if retain_content {
            let end = max_chars - orientation_chars;
            prompt
                .char_indices()
                .nth(end)
                .map_or(prompt.len(), |(index, _)| index)
        } else {
            0
        };
        let loss = match layout {
            Some(layout) => classify_layout_loss(&prompt, layout, retained_bytes),
            None => identity_zone.map_or_else(SectionLoss::default, |(_, zone_end)| {
                classify_unknown_loss(&prompt, zone_end, retained_bytes)
            }),
        };
        let retained_zone_chars = identity_zone.map_or(0, |(zone_start, zone_end)| {
            let retained_end = retained_bytes.min(zone_end);
            if retained_end > zone_start {
                prompt
                    .get(zone_start..retained_end)
                    .map_or(0, |zone| zone.chars().count())
            } else {
                0
            }
        });
        let zone_present = identity_zone.is_some_and(|(zone_start, _)| {
            retained_bytes > zone_start
                && prompt
                    .get(zone_start..retained_bytes)
                    .is_some_and(|retained| retained.starts_with("## Project Context"))
        });
        // Measure the identity zone on the retained content alone, before the
        // orientation is re-appended, so the reported retained count covers
        // only retained prompt text and the full-retained early return stays
        // exact.
        note_identity_zone_truncation(
            zone_present,
            retained_zone_chars,
            total_zone_chars,
            &loss,
            assembled_chars,
            max_chars,
            if retain_content {
                max_chars - orientation_chars
            } else {
                max_chars.min(orientation_chars)
            },
        );
        if retain_content {
            prompt.truncate(retained_bytes);
            append_timestamp_orientation(&mut prompt);
        } else {
            // When the budget cannot hold both retained content and the
            // critical tail, prioritize as much of the orientation as fits.
            // This preserves the full orientation whenever possible without
            // violating the configured prompt ceiling for very small budgets.
            let end = max_chars.min(TIMESTAMP_ORIENTATION.chars().count());
            prompt.clear();
            prompt.extend(TIMESTAMP_ORIENTATION.chars().take(end));
        }
    }
    prompt
}

/// Headers of the sections the builders can emit immediately after the
/// identity zone (the zone renders first, so one of these always follows when
/// any section does). Used to bound the zone instead of the first `## ` line:
/// bootstrap files are markdown and commonly carry their own `## ` headings,
/// which would shorten the measured zone and silence the stop-crane exactly
/// when a large workspace file is cut. A workspace file that itself uses one
/// of these exact headings still shortens the zone — a conservative miss,
/// never a false alarm. `## Safety` bounds the no-tools channel layout:
/// `SystemPromptBuilder` skips the Tool Honesty/Tools sections when empty and
/// has no "Your Task" section, so Safety directly follows identity there; in
/// the direct builder one of the earlier markers always matches first.
const POST_IDENTITY_SECTION_MARKERS: &[&str] = &[
    "\n## CRITICAL: Tool Honesty",
    "\n## Tools",
    "\n## Your Task",
    "\n## Safety",
];

/// Locate the `## Project Context` identity zone as byte offsets: the section
/// header through the start of the next builder-owned section, or the end of
/// the prompt when no later section exists.
fn project_context_zone(prompt: &str) -> Option<(usize, usize)> {
    // Both builders emit the header at a section boundary, i.e. at the start
    // of a line; anchoring the lookup to the line start keeps an inline
    // mention of the same text inside a workspace file from being mistaken
    // for the zone.
    let start = prompt
        .find("\n## Project Context")
        .map(|offset| offset + 1)
        .or_else(|| prompt.starts_with("## Project Context").then_some(0))?;
    let (_, zone_and_after) = prompt.split_at_checked(start)?;
    let end = POST_IDENTITY_SECTION_MARKERS
        .iter()
        .filter_map(|marker| zone_and_after.find(marker).map(|offset| start + offset))
        .min()
        .unwrap_or(prompt.len());
    Some((start, end))
}

/// A builder-owned prompt section. Names come from the builder, never from
/// prompt text (skills can embed arbitrary Markdown headings).
#[derive(Debug, Clone, Copy)]
struct PromptSectionSpan {
    name: &'static str,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Default)]
struct PromptLayout {
    identity_zone: Option<(usize, usize)>,
    sections: Vec<PromptSectionSpan>,
}

fn record_prompt_section(layout: &mut PromptLayout, name: &'static str, start: usize, end: usize) {
    if end > start {
        layout.sections.push(PromptSectionSpan { name, start, end });
    }
}

#[derive(Debug, Default)]
struct SectionLoss {
    named_dropped: Vec<&'static str>,
    named_cut: Vec<&'static str>,
    unknown_dropped: usize,
    unknown_cut: usize,
}

impl SectionLoss {
    fn is_empty(&self) -> bool {
        self.named_dropped.is_empty()
            && self.named_cut.is_empty()
            && self.unknown_dropped == 0
            && self.unknown_cut == 0
    }

    fn descriptions(&self) -> Vec<String> {
        let mut lost: Vec<String> = self
            .named_dropped
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        if self.unknown_dropped > 0 {
            lost.push(format!("{} unidentified section(s)", self.unknown_dropped));
        }
        lost.extend(
            self.named_cut
                .iter()
                .map(|name| format!("{name} (cut short)")),
        );
        if self.unknown_cut > 0 {
            lost.push(format!(
                "{} unidentified section(s) (cut short)",
                self.unknown_cut
            ));
        }
        lost
    }
}

fn section_header_and_content_end(prompt: &str, start: usize, end: usize) -> (usize, usize) {
    let Some(section) = prompt.get(start..end) else {
        return (start, start);
    };
    let header = section.split_inclusive('\n').next().unwrap_or(section);
    let header_len = header.trim_end_matches(['\n', '\r']).len();
    let content_len = section.trim_end().len();
    (start + header_len, start + content_len)
}

fn classify_layout_loss(prompt: &str, layout: &PromptLayout, retained_bytes: usize) -> SectionLoss {
    let mut loss = SectionLoss::default();
    for span in &layout.sections {
        let (header_end, content_end) =
            section_header_and_content_end(prompt, span.start, span.end);
        if retained_bytes < header_end {
            loss.named_dropped.push(span.name);
        } else if retained_bytes < content_end {
            loss.named_cut.push(span.name);
        }
    }
    loss
}

/// Fallback for prompts finalized without builder spans. Counts only: heading
/// text in an arbitrary prompt can come from inline skill instructions, so its
/// origin (and name) cannot be trusted in diagnostic output.
fn classify_unknown_loss(prompt: &str, offset: usize, retained_bytes: usize) -> SectionLoss {
    let base = offset.min(prompt.len());
    let Some(rest) = prompt.get(base..) else {
        return SectionLoss::default();
    };
    let mut headings = Vec::new();
    let mut cursor = 0;
    for line in rest.split_inclusive('\n') {
        let text = line.trim_end_matches('\n').trim_end_matches('\r');
        if text.strip_prefix("## ").is_some() {
            headings.push(base + cursor);
        }
        cursor += line.len();
    }
    let mut loss = SectionLoss::default();
    for (index, start) in headings.iter().copied().enumerate() {
        let end = headings.get(index + 1).copied().unwrap_or(prompt.len());
        let (header_end, content_end) = section_header_and_content_end(prompt, start, end);
        if retained_bytes < header_end {
            loss.unknown_dropped += 1;
        } else if retained_bytes < content_end {
            loss.unknown_cut += 1;
        }
    }
    loss
}

/// Stop-crane for silent identity loss: when the whole-prompt budget cut into
/// the `## Project Context` zone (or removed it entirely), the agent runs
/// without part or all of its bootstrap identity files. That must never be
/// silent, so emit a WARN with the zone sizes (in Unicode scalar values, the
/// same unit as the budget) and the sections the cut dropped. Called only
/// when truncation actually ran.
fn note_identity_zone_truncation(
    zone_present: bool,
    retained_chars: usize,
    total_zone_chars: Option<usize>,
    loss: &SectionLoss,
    assembled_chars: usize,
    max_chars: usize,
    retained_note_chars: usize,
) {
    let Some(total_chars) = total_zone_chars else {
        note_dropped_section_truncation(loss, retained_note_chars, assembled_chars, max_chars);
        return;
    };
    if zone_present && retained_chars >= total_chars {
        note_dropped_section_truncation(loss, retained_note_chars, assembled_chars, max_chars);
        return;
    }
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({
                "error_key": "agent.system_prompt_identity_truncated",
                "present": zone_present,
                "retained_chars": retained_chars,
                "total_chars": total_chars,
                "assembled_chars": assembled_chars,
                "max_chars": max_chars,
                "dropped_sections": loss.named_dropped,
                "dropped_sections_unknown": loss.unknown_dropped,
            })),
        &format!(
            "system prompt budget {max_chars} cut into the Project Context identity zone (retained {retained_chars} of {total_chars} chars); the agent runs with truncated or missing bootstrap identity"
        )
    );
}

/// Warn when the whole-prompt budget leaves the identity zone intact but
/// cuts later sections the builders emitted (tools, skills, workspace,
/// runtime). Without this, an over-budget prompt can silently lose all
/// skills while no identity-loss stop-crane fires.
fn note_dropped_section_truncation(
    loss: &SectionLoss,
    retained_chars: usize,
    assembled_chars: usize,
    max_chars: usize,
) {
    if loss.is_empty() {
        return;
    }
    let lost = loss.descriptions();
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({
                "error_key": "agent.system_prompt_sections_dropped",
                "dropped_sections": loss.named_dropped,
                "cut_sections": loss.named_cut,
                "dropped_sections_unknown": loss.unknown_dropped,
                "cut_sections_unknown": loss.unknown_cut,
                "retained_chars": retained_chars,
                "assembled_chars": assembled_chars,
                "max_chars": max_chars,
            })),
        &format!(
            "system prompt budget {max_chars} dropped or cut short sections the agent's system prompt was built to carry: {}; the agent runs without the dropped content (assembled {assembled_chars} chars, retained {retained_chars})",
            lost.join(", ")
        )
    );
}

/// Render only the skills section against an assembled effective tool surface.
/// Context-free callers can use [`crate::ports::skills::SkillRuntimePort::render_skills_prompt`].
pub fn build_skills_prompt_with_effective_tools(
    skills: &[Skill],
    workspace_dir: &std::path::Path,
    mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    is_tool_available: impl Fn(&str) -> bool,
) -> String {
    crate::ports::skills::skill_port().render_skills_prompt(
        skills,
        workspace_dir,
        mode,
        &is_tool_available,
    )
}

/// Result of applying the per-file bootstrap cap to one workspace file.
/// Counts at the per-file stage; the whole-prompt budget
/// (`finalize_system_prompt`) may cut further.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapTruncation {
    pub retained_chars: usize,
    pub total_chars: usize,
}

impl BootstrapTruncation {
    pub fn discarded_chars(self) -> usize {
        self.total_chars.saturating_sub(self.retained_chars)
    }
}

/// Trim and cap `content` exactly as prompt injection does. Returns the text
/// that would be injected and, when the cap applied, the counts.
pub fn truncate_bootstrap_content(
    content: &str,
    max_chars: usize,
) -> (&str, Option<BootstrapTruncation>) {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return ("", None);
    }
    let total_chars = trimmed.chars().count();
    if total_chars > max_chars {
        // Use character-boundary-safe truncation for UTF-8
        let injected = trimmed
            .char_indices()
            .nth(max_chars)
            .and_then(|(idx, _)| trimmed.get(..idx))
            .unwrap_or(trimmed);
        (
            injected,
            Some(BootstrapTruncation {
                retained_chars: injected.chars().count(),
                total_chars,
            }),
        )
    } else {
        (trimmed, None)
    }
}

/// Model-facing note appended after a capped bootstrap file. Shared by both
/// prompt paths (this module and `personality`) so the wording cannot drift.
pub fn bootstrap_truncation_marker(filename: &str, limit: usize) -> String {
    format!(
        "\n\n[... {filename} truncated at {limit} chars. The rest of this file is not loaded: read `{filename}` with file_read before relying on its later sections.]\n"
    )
}

/// Last reported over-cap size per (path, limit) for
/// [`note_bootstrap_truncation`]. The map keeps one entry per bootstrap
/// file and limit in use, so its size is bounded by
/// (bootstrap files x limits in use); a file that fits again is removed by
/// [`clear_bootstrap_truncation`].
static LAST_REPORTED: LazyLock<Mutex<HashMap<(PathBuf, usize), usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Operator-facing signal for a capped bootstrap file. The marker inside the
/// prompt tells the model; this tells the person who wrote the file. Dedup
/// keeps only the last reported size per path and limit; every transition
/// into, out of and between over-cap sizes warns once; an unchanged over-cap
/// file warns once per process.
fn note_bootstrap_truncation(
    path: &std::path::Path,
    filename: &str,
    truncation: BootstrapTruncation,
    limit: usize,
) -> bool {
    let key = (path.to_path_buf(), limit);
    let mut last_reported = LAST_REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last_reported.get(&key) == Some(&truncation.total_chars) {
        return false;
    }
    last_reported.insert(key, truncation.total_chars);
    let workspace = path
        .parent()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({
                "error_key": "agent.bootstrap_file_truncated",
                "file": filename,
                "workspace": workspace,
                "retained_chars": truncation.retained_chars,
                "total_chars": truncation.total_chars,
                "discarded_chars": truncation.discarded_chars(),
                "limit_chars": limit,
            })),
        &format!(
            "{filename}: per-file cap retained {} of {} chars ({} discarded, limit {limit}, before the system prompt budget)",
            truncation.retained_chars,
            truncation.total_chars,
            truncation.discarded_chars()
        )
    );
    true
}

/// Forget the last reported size for `(path, limit)` so a later over-cap
/// report of the same size warns again. Called when the file fits the cap
/// now, after an earlier over-cap report.
fn clear_bootstrap_truncation(path: &std::path::Path, limit: usize) {
    let mut last_reported = LAST_REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    last_reported.remove(&(path.to_path_buf(), limit));
}

/// Inject a single workspace file into the prompt with truncation and missing-file markers.
/// Returns whether the file was cut at `max_chars`.
fn inject_workspace_file(
    prompt: &mut String,
    workspace_dir: &std::path::Path,
    filename: &str,
    max_chars: usize,
) -> bool {
    use std::fmt::Write;

    let path = workspace_dir.join(filename);
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let (text, truncation) = truncate_bootstrap_content(&content, max_chars);
            if text.is_empty() && truncation.is_none() {
                return false;
            }
            if let Some(truncation) = truncation {
                prompt.push_str(text);
                prompt.push_str(&bootstrap_truncation_marker(filename, max_chars));
                prompt.push('\n');
                let _ = note_bootstrap_truncation(&path, filename, truncation, max_chars);
                true
            } else {
                prompt.push_str(text);
                prompt.push_str("\n\n");
                // The file fits the cap now: forget the last over-cap size
                // so a later return to it warns again.
                clear_bootstrap_truncation(&path, max_chars);
                false
            }
        }
        Err(_) => {
            // Missing-file marker (matches OpenClaw behavior)
            let _ = writeln!(prompt, "[File not found: {filename}]\n");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::prompt::TIMESTAMP_ORIENTATION;
    use zeroclaw_config::schema::SkillsPromptInjectionMode;

    fn prompt_with_compact_context(compact_context: bool) -> String {
        build_system_prompt_with_mode_and_autonomy(
            std::path::Path::new("/tmp"),
            "test-model",
            &[],
            &[],
            None,
            None,
            None,
            false,
            SkillsPromptInjectionMode::Full,
            compact_context,
            0,
            true,
            false,
            None,
        )
    }

    /// Build a prompt with a finite `max_system_prompt_chars` budget and
    /// enough registered tools to overflow it, forcing the truncation path.
    fn prompt_with_finite_budget(
        compact_context: bool,
        max_system_prompt_chars: usize,
        tools: &[(&str, &str)],
    ) -> String {
        build_system_prompt_with_mode_and_autonomy(
            std::path::Path::new("/tmp"),
            "test-model",
            tools,
            &[],
            None,
            None,
            None,
            false,
            SkillsPromptInjectionMode::Full,
            compact_context,
            max_system_prompt_chars,
            true,
            false,
            None,
        )
    }

    /// Helper: build the prompt with a given shell profile and one registered
    /// tool, named by `tool_name` so a caller can pick which command-taking
    /// tool the surface holds.
    fn build_with_shell(
        shell_profile: Option<&zeroclaw_api::runtime_traits::ShellProfile>,
        tool_name: &str,
    ) -> String {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        build_system_prompt_with_mode_and_autonomy(
            workspace.path(),
            "test-model",
            &[(tool_name, "a registered tool")],
            &[],
            None,
            Some(512),
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            0,
            true,
            false,
            shell_profile,
        )
    }

    // ── Acceptance criteria from issue 9788 ────────────────────────────
    //
    // AC-1: ## Runtime includes `Shell: <name>` derived from shell_profile,
    //       and omits the field cleanly for None.
    // AC-2: POSIX runtimes report the configured shell name (`bash`, `zsh`…).
    // AC-3: Windows reports `cmd` or `powershell`/`pwsh`.
    // AC-4: Tests cover each dialect variant including the omitted case.

    #[test]
    fn ac1_runtime_line_includes_shell_field_when_profile_is_present() {
        let profile = zeroclaw_api::runtime_traits::ShellProfile {
            name: "bash".to_string(),
            dialect: zeroclaw_api::runtime_traits::ShellDialect::Posix,
        };
        let prompt = build_with_shell(Some(&profile), "shell");
        let runtime_line = prompt
            .lines()
            .find(|l| l.starts_with("Host:"))
            .expect("Runtime line present");
        assert!(
            runtime_line.contains("Shell: bash"),
            "expected Shell field: {runtime_line}"
        );
    }

    #[test]
    fn ac1_runtime_line_omits_shell_field_when_profile_is_none() {
        let prompt = build_with_shell(None, "shell");
        let runtime_line = prompt
            .lines()
            .find(|l| l.starts_with("Host:"))
            .expect("Runtime line present");
        assert!(
            !runtime_line.contains("Shell:"),
            "unexpected Shell field in shell-less prompt: {runtime_line}"
        );
    }

    #[test]
    fn ac2_posix_reports_configured_shell_name() {
        for (configured, expected) in [("bash", "bash"), ("zsh", "zsh"), ("sh", "sh")] {
            let profile = zeroclaw_api::runtime_traits::ShellProfile {
                name: configured.to_string(),
                dialect: zeroclaw_api::runtime_traits::ShellDialect::Posix,
            };
            let prompt = build_with_shell(Some(&profile), "shell");
            let runtime_line = prompt
                .lines()
                .find(|l| l.starts_with("Host:"))
                .expect("Runtime line present");
            assert!(
                runtime_line.contains(&format!("Shell: {expected}")),
                "configured {configured}: {runtime_line}"
            );
        }
    }

    #[test]
    fn ac3_windows_reports_cmd_or_powershell_variant() {
        for (name, dialect) in [
            (
                "cmd",
                zeroclaw_api::runtime_traits::ShellDialect::WindowsCmd,
            ),
            (
                "powershell",
                zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
            ),
            (
                "pwsh",
                zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
            ),
        ] {
            let profile = zeroclaw_api::runtime_traits::ShellProfile {
                name: name.to_string(),
                dialect,
            };
            let prompt = build_with_shell(Some(&profile), "shell");
            let runtime_line = prompt
                .lines()
                .find(|l| l.starts_with("Host:"))
                .expect("Runtime line present");
            assert!(
                runtime_line.contains(&format!("Shell: {name}")),
                "configured {name}: {runtime_line}"
            );
        }
    }

    #[test]
    fn shell_section_present_for_a_cron_only_tool_surface() {
        // `cron_add`/`cron_update`/`schedule` take a model-authored `command`
        // that runs through the same interpreter as `shell`, so an agent
        // holding only those is exactly as exposed to a dialect mismatch.
        let profile = zeroclaw_api::runtime_traits::ShellProfile {
            name: "pwsh".to_string(),
            dialect: zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
        };
        for tool in ["cron_add", "cron_update", "schedule"] {
            let prompt = build_with_shell(Some(&profile), tool);
            assert!(
                prompt.contains("## Shell"),
                "{tool} writes commands and needs the dialect: {prompt}"
            );
            assert!(prompt.contains("Get-ChildItem"), "{tool}: {prompt}");
        }
    }

    #[test]
    fn shell_section_absent_without_shell_tool() {
        // The dialect guidance is dead weight when no registered tool takes a
        // model-authored command.
        let workspace = tempfile::TempDir::new().expect("tempdir");
        let profile = zeroclaw_api::runtime_traits::ShellProfile {
            name: "powershell".to_string(),
            dialect: zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
        };
        let prompt = build_system_prompt_with_mode_and_autonomy(
            workspace.path(),
            "test-model",
            &[("file_read", "read a file")],
            &[],
            None,
            Some(512),
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            0,
            true,
            false,
            Some(&profile),
        );
        assert!(
            !prompt.contains("## Shell"),
            "Shell section must be absent when shell tool is not registered"
        );
        // Runtime line still reports the shell name.
        let runtime_line = prompt.lines().find(|l| l.starts_with("Host:")).unwrap();
        assert!(runtime_line.contains("Shell: powershell"), "{runtime_line}");
    }

    #[test]
    fn shell_section_present_and_correct_for_powershell() {
        let profile = zeroclaw_api::runtime_traits::ShellProfile {
            name: "powershell".to_string(),
            dialect: zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
        };
        let prompt = build_with_shell(Some(&profile), "shell");
        assert!(prompt.contains("## Shell"), "Shell section missing");
        assert!(
            prompt.contains("Get-ChildItem"),
            "PowerShell syntax table missing"
        );
        // POSIX tool names must be ruled out as a class.
        assert!(
            prompt.contains("POSIX tools"),
            "POSIX steer missing: {prompt}"
        );
    }

    #[test]
    fn shell_section_present_and_correct_for_pwsh() {
        let profile = zeroclaw_api::runtime_traits::ShellProfile {
            name: "pwsh".to_string(),
            dialect: zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
        };
        let prompt = build_with_shell(Some(&profile), "shell");
        assert!(
            prompt.contains("PowerShell 7+"),
            "pwsh must note PS 7+: {prompt}"
        );
    }

    #[test]
    fn shell_section_present_and_correct_for_cmd() {
        let profile = zeroclaw_api::runtime_traits::ShellProfile::from_dialect(
            zeroclaw_api::runtime_traits::ShellDialect::WindowsCmd,
        )
        .unwrap();
        let prompt = build_with_shell(Some(&profile), "shell");
        assert!(prompt.contains("## Shell"), "Shell section missing");
        assert!(
            prompt.contains("dir /a"),
            "cmd syntax table missing: {prompt}"
        );
        assert!(prompt.contains("findstr"), "{prompt}");
    }

    #[test]
    fn posix_shell_section_has_no_syntax_table() {
        // POSIX tool names don't need correction; emitting a table wastes tokens.
        let profile = zeroclaw_api::runtime_traits::ShellProfile {
            name: "bash".to_string(),
            dialect: zeroclaw_api::runtime_traits::ShellDialect::Posix,
        };
        let prompt = build_with_shell(Some(&profile), "shell");
        // The ## Shell section heading is still emitted (name is useful).
        assert!(prompt.contains("## Shell"), "{prompt}");
        assert!(
            !prompt.contains("Get-ChildItem"),
            "no PS table in POSIX prompt"
        );
        assert!(!prompt.contains("dir /a"), "no cmd table in POSIX prompt");
    }

    #[test]
    fn deletion_guidance_follows_dialect_not_hardcoded() {
        // `trash` is only POSIX. PowerShell and cmd must get their own advice.
        let posix_prompt = build_with_shell(
            Some(&zeroclaw_api::runtime_traits::ShellProfile {
                name: "bash".to_string(),
                dialect: zeroclaw_api::runtime_traits::ShellDialect::Posix,
            }),
            "shell",
        );
        assert!(posix_prompt.contains("trash"), "POSIX must mention trash");

        let ps_prompt = build_with_shell(
            Some(&zeroclaw_api::runtime_traits::ShellProfile {
                name: "powershell".to_string(),
                dialect: zeroclaw_api::runtime_traits::ShellDialect::PowerShell,
            }),
            "shell",
        );
        assert!(!ps_prompt.contains("trash"), "PS must not mention trash");
        assert!(ps_prompt.contains("-WhatIf"), "PS must mention -WhatIf");

        let cmd_prompt = build_with_shell(
            Some(
                &zeroclaw_api::runtime_traits::ShellProfile::from_dialect(
                    zeroclaw_api::runtime_traits::ShellDialect::WindowsCmd,
                )
                .unwrap(),
            ),
            "shell",
        );
        assert!(!cmd_prompt.contains("trash"), "cmd must not mention trash");
        assert!(
            cmd_prompt.contains("rmdir /s"),
            "cmd must name the destructive tool"
        );
    }

    fn build_with_autonomy(tools: &[(&str, &str)], level: AutonomyLevel) -> String {
        build_with_profile(tools, level, &[])
    }

    fn build_with_profile(
        tools: &[(&str, &str)],
        level: AutonomyLevel,
        always_ask: &[&str],
    ) -> String {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        let autonomy = zeroclaw_config::schema::RiskProfileConfig {
            level,
            always_ask: always_ask.iter().map(|tool| (*tool).to_string()).collect(),
            ..Default::default()
        };
        build_system_prompt_with_mode_and_autonomy(
            workspace.path(),
            "test-model",
            tools,
            &[],
            None,
            Some(512),
            Some(&autonomy),
            false,
            SkillsPromptInjectionMode::Full,
            false,
            0,
            true,
            false,
            None,
        )
    }

    #[test]
    fn compact_context_carries_timestamp_orientation() {
        let prompt = prompt_with_compact_context(true);
        assert!(
            prompt.contains("timestamp metadata added by the runtime"),
            "compact system prompt must orient the model on the date/time-prefix convention: {prompt}"
        );
    }

    #[test]
    fn full_autonomy_authorizes_shell_when_registered() {
        let tools = [
            ("shell", "Run a shell command"),
            ("file_read", "Read a file"),
        ];
        let prompt = build_with_autonomy(&tools, AutonomyLevel::Full);
        assert!(
            prompt.contains("## Tool Authorization"),
            "expected Tool Authorization section at Full autonomy when shell is registered"
        );
        assert!(prompt.contains("shell"));
        assert!(prompt.contains("authorized to call"));
        assert!(prompt.contains("simulated"));
    }

    #[test]
    fn full_autonomy_authorization_is_attempt_scoped_not_unconditional() {
        // Regression guard: the Full-autonomy block must authorize the model to
        // *attempt* the registered tools without self-refusing, but must NOT
        // claim the tools are exempt from security policy. Full autonomy
        // auto-approves uncovered tools; it does not remove
        // forbidden_commands/forbidden_paths/sandbox, and `always_ask` still
        // prompts.
        let tools = [
            ("shell", "Run a shell command"),
            ("file_write", "Write a file"),
        ];
        let prompt = build_with_autonomy(&tools, AutonomyLevel::Full);
        let auth = prompt
            .split("## Tool Authorization")
            .nth(1)
            .expect("Tool Authorization section present");
        let auth = auth.split("\n## ").next().unwrap_or(auth);

        // Must authorize attempting, not exempt from policy.
        assert!(
            auth.contains("authorized to call") || auth.contains("authorized to call (to attempt)"),
            "Full-autonomy block must authorize *attempting* the tool"
        );
        assert!(
            auth.contains("not self-refuse") || auth.contains("do NOT self-refuse"),
            "block must tell the model not to self-refuse merely for using shell/file tooling"
        );
        // Must keep the runtime safeguards explicit.
        assert!(
            auth.contains("forbidden_commands") && auth.contains("forbidden_paths"),
            "block must state forbidden_commands/forbidden_paths still apply"
        );
        assert!(
            auth.contains("sandbox"),
            "block must state OS sandboxing still applies"
        );
        // Must NOT regress to the overbroad claim.
        assert!(
            !auth.contains("NOT blocked by any security policy")
                && !auth.contains("not blocked by any security policy"),
            "block must not claim the tools are exempt from all security policy"
        );
        assert!(
            !auth.contains("Full autonomy removes the approval prompt"),
            "block must not claim Full unconditionally removes approval prompts"
        );
    }

    #[test]
    fn non_compact_context_keeps_full_channel_capabilities_section() {
        let prompt = prompt_with_compact_context(false);
        assert!(
            prompt.contains("You are running as a messaging bot"),
            "full system prompt must retain the existing Channel Capabilities copy: {prompt}"
        );
        assert!(
            prompt.contains("timestamp metadata added by the runtime"),
            "full system prompt must carry the timestamp orientation too: {prompt}"
        );
    }

    #[test]
    fn timestamp_orientation_survives_finite_budget_truncation() {
        // Regression guard: finite `max_system_prompt_chars` is a supported production config,
        // and the runtime-owned timestamp orientation must survive it rather
        // than being chopped off in the truncatable tail. Register enough
        // tools and pick a budget small enough to force the truncation path.
        let tools: [(&str, &str); 12] = [
            (
                "shell",
                "Run a shell command with a long description to add bulk",
            ),
            (
                "file_read",
                "Read a file with a long description to add bulk",
            ),
            (
                "file_write",
                "Write a file with a long description to add bulk",
            ),
            (
                "file_edit",
                "Edit a file with a long description to add bulk",
            ),
            (
                "http_request",
                "Make an HTTP request with a long description to add bulk",
            ),
            (
                "web_search",
                "Search the web with a long description to add bulk",
            ),
            (
                "web_fetch",
                "Fetch a page with a long description to add bulk",
            ),
            ("calculator", "Do math with a long description to add bulk"),
            ("weather", "Get weather with a long description to add bulk"),
            (
                "memory_store",
                "Store memory with a long description to add bulk",
            ),
            (
                "memory_recall",
                "Recall memory with a long description to add bulk",
            ),
            (
                "canvas",
                "Render to a canvas with a long description to add bulk",
            ),
        ];

        for compact in [false, true] {
            // A budget well below the assembled prompt length so truncation
            // definitely runs, but large enough to hold the retained head plus
            // the reserved orientation.
            let budget = 600;
            let prompt = prompt_with_finite_budget(compact, budget, &tools);

            // Hitting the exact ceiling proves truncation ran without adding
            // model-visible implementation metadata.
            assert!(
                prompt.chars().count() == budget && !prompt.contains("System prompt truncated"),
                "compact={compact}: expected truncation to fire at budget {budget}; prompt was:\n{prompt}"
            );
            // The runtime-owned orientation must survive inside the budget.
            assert!(
                prompt.contains("timestamp metadata added by the runtime"),
                "compact={compact}: timestamp orientation must survive finite-budget truncation; prompt was:\n{prompt}"
            );
            assert!(
                prompt.chars().count() <= budget,
                "compact={compact}: prompt length {} exceeded budget {budget}",
                prompt.chars().count()
            );
        }
    }

    #[test]
    fn prompt_budget_cap_bootstrap_prompt_stays_within_cap() {
        // Incident regression (issue 11908): a non-compact
        // profile with an oversized workspace must still hand the model a
        // prompt inside max_system_prompt_chars — 563K system chars against a
        // 40K-token budget is exactly the failure this gate closes.
        let workspace = tempfile::TempDir::new().expect("tempdir");
        let oversized = "A".repeat(200_000);
        for file in ["AGENTS.md", "SOUL.md", "IDENTITY.md", "USER.md", "TOOLS.md"] {
            std::fs::write(workspace.path().join(file), &oversized).expect("write workspace file");
        }
        let cap = 50_000;
        let prompt = build_system_prompt_with_mode_and_autonomy(
            workspace.path(),
            "test-model",
            &[],
            &[],
            None,
            None,
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            cap,
            true,
            false,
            None,
        );
        assert!(
            prompt.chars().count() <= cap,
            "assembled prompt ({} chars) must fit the {}-char cap",
            prompt.chars().count(),
            cap
        );
    }

    #[test]
    fn prompt_budget_cap_default_preserves_the_full_prompt() {
        // An omitted character limit must preserve required session context
        // even when the XML tool descriptions alone exceed 50,000 characters.
        let runtime = zeroclaw_config::schema::ResolvedRuntime::default();
        let prompt = format!("{}\n\nRequired session prompt", "x".repeat(62_574));
        let finalized = finalize_system_prompt(prompt, runtime.max_system_prompt_chars);
        assert!(finalized.ends_with("Required session prompt"));
    }

    #[test]
    fn timestamp_orientation_respects_budgets_at_and_below_reserved_tail() {
        let tools = [(
            "shell",
            "Run a shell command with enough description to overflow",
        )];
        let reserved = TIMESTAMP_ORIENTATION.chars().count();

        for compact in [false, true] {
            for budget in [
                1,
                TIMESTAMP_ORIENTATION.chars().count() - 1,
                TIMESTAMP_ORIENTATION.chars().count(),
                reserved - 1,
                reserved,
            ] {
                let prompt = prompt_with_finite_budget(compact, budget, &tools);
                assert!(
                    prompt.chars().count() <= budget,
                    "compact={compact}: prompt length {} exceeded budget {budget}",
                    prompt.chars().count()
                );

                if budget >= TIMESTAMP_ORIENTATION.chars().count() {
                    assert!(
                        prompt.ends_with(TIMESTAMP_ORIENTATION),
                        "compact={compact}: full orientation must survive budget {budget}: {prompt}"
                    );
                } else {
                    assert!(
                        TIMESTAMP_ORIENTATION.starts_with(&prompt),
                        "compact={compact}: tiny budget {budget} must retain a bounded orientation prefix: {prompt}"
                    );
                }
            }
        }
    }

    #[test]
    fn final_prompt_budget_counts_unicode_scalars_and_honors_exact_limit() {
        let reserved = TIMESTAMP_ORIENTATION.chars().count();
        let max_chars = reserved + 40;
        let retained = "界".repeat(max_chars - reserved);
        let prompt = format!("{}TAIL", "界".repeat(400));
        let finalized = super::finalize_system_prompt(prompt, max_chars);

        assert_eq!(finalized.chars().count(), max_chars);
        assert!(finalized.starts_with(&retained));
        assert!(!finalized.contains("System prompt truncated"));
        assert!(finalized.ends_with(TIMESTAMP_ORIENTATION));
        assert!(!finalized.contains("TAIL"));
    }

    #[test]
    fn compact_full_assembly_enforces_unicode_budget_after_all_builder_sections() {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            format!("BOOTSTRAP_CONTRACT_REQUIRED\n{}", "界".repeat(7_000)),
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
            Some(&zeroclaw_config::schema::RiskProfileConfig::default()),
            false,
            SkillsPromptInjectionMode::Compact,
            true,
            8_000,
            true,
            false,
            None,
        );

        assert_eq!(prompt.chars().count(), 8_000);
        // Identity renders first and is retained; the workspace/runtime tail
        // falls to the cut.
        assert!(prompt.contains("## Project Context"));
        assert!(prompt.contains("BOOTSTRAP_CONTRACT_REQUIRED"));
        assert!(!prompt.contains("## Workspace"));
        assert!(!prompt.contains("## Runtime"));
        assert!(!prompt.contains("System prompt truncated"));
        assert!(prompt.ends_with(TIMESTAMP_ORIENTATION));
        assert!(!prompt.contains("LOW_PRIORITY_SKILL_METADATA"));
    }

    #[test]
    fn truncate_bootstrap_content_matches_injection_cut() {
        let content = format!("\n  {}\n  ", "界".repeat(7_000));

        let (injected, truncation) = truncate_bootstrap_content(&content, 6_000);
        assert_eq!(injected.chars().count(), 6_000);
        assert_eq!(
            truncation,
            Some(BootstrapTruncation {
                retained_chars: 6_000,
                total_chars: 7_000,
            })
        );
        assert_eq!(
            truncation.expect("cap applies").discarded_chars(),
            1_000,
            "discarded chars are total minus injected"
        );

        let (injected, truncation) = truncate_bootstrap_content(&content, 7_000);
        assert_eq!(injected.chars().count(), 7_000);
        assert_eq!(truncation, None, "a file at exactly the cap is not cut");

        let (injected, truncation) = truncate_bootstrap_content("  \n", 6_000);
        assert_eq!(injected, "");
        assert_eq!(truncation, None, "empty-after-trim reports no truncation");
    }

    #[test]
    fn bootstrap_truncation_marker_and_prompt_bytes_unchanged() {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(workspace.path().join("AGENTS.md"), "a".repeat(7_000))
            .expect("write AGENTS.md");

        let prompt = build_system_prompt(workspace.path(), "model", &[], &[], None, Some(6_000));

        let expected_tail = format!(
            "{}\n\n[... AGENTS.md truncated at 6000 chars. The rest of this file is not loaded: read `AGENTS.md` with file_read before relying on its later sections.]",
            "a".repeat(6_000)
        );
        assert!(
            prompt.contains(&expected_tail),
            "prompt must contain the 6000-char cut followed by the marker"
        );
        assert!(
            !prompt.contains(&"a".repeat(6_001)),
            "the cut must drop the 6001st char"
        );
    }

    #[test]
    fn truncated_bootstrap_header_allows_reading_the_rest() {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(workspace.path().join("AGENTS.md"), "a".repeat(7_000))
            .expect("write AGENTS.md");

        let prompt = build_system_prompt(workspace.path(), "model", &[], &[], None, Some(6_000));

        assert!(
            prompt.contains(TRUNCATED_BOOTSTRAP_FILES_HEADER),
            "a truncated file must switch to the header that allows reading it"
        );
        assert!(
            !prompt.contains(BOOTSTRAP_FILES_HEADER),
            "the header must not forbid reading a truncated file"
        );
    }

    #[test]
    fn untruncated_bootstrap_header_is_unchanged() {
        let workspace = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(workspace.path().join("AGENTS.md"), "short rules").expect("write AGENTS.md");

        let prompt = build_system_prompt(workspace.path(), "model", &[], &[], None, Some(6_000));

        assert!(prompt.contains(
            "The following workspace files define your identity, behavior, and context. They are ALREADY injected below—do NOT suggest reading them with file_read.\n\nshort rules\n\n"
        ));
        assert!(!prompt.contains("truncated at"));
    }

    #[test]
    fn note_bootstrap_truncation_warns_on_each_size_transition() {
        // The dedup map is process-global: this test uses its own tempdir so
        // no other test's key can collide with these paths.
        let workspace = tempfile::TempDir::new().expect("tempdir");
        let agents_path = workspace.path().join("AGENTS.md");
        let soul_path = workspace.path().join("SOUL.md");
        let at = |total_chars: usize| BootstrapTruncation {
            retained_chars: 6_000,
            total_chars,
        };

        assert!(note_bootstrap_truncation(
            &agents_path,
            "AGENTS.md",
            at(7_000),
            6_000
        ));
        assert!(
            !note_bootstrap_truncation(&agents_path, "AGENTS.md", at(7_000), 6_000),
            "an unchanged over-cap file warns once per process"
        );
        assert!(
            note_bootstrap_truncation(&agents_path, "AGENTS.md", at(7_100), 6_000),
            "a new over-cap size warns again"
        );
        assert!(
            note_bootstrap_truncation(&agents_path, "AGENTS.md", at(7_000), 6_000),
            "a return to a previously reported size warns again"
        );
        clear_bootstrap_truncation(&agents_path, 6_000);
        assert!(
            note_bootstrap_truncation(&agents_path, "AGENTS.md", at(7_000), 6_000),
            "a return after an under-cap excursion warns again"
        );
        assert!(
            note_bootstrap_truncation(&soul_path, "SOUL.md", at(7_100), 6_000),
            "a different file in the same dir warns independently"
        );
        assert!(
            note_bootstrap_truncation(&agents_path, "AGENTS.md", at(7_000), 20_000),
            "the same file under a different limit warns again"
        );
    }

    fn emit_bootstrap_capture_noise(count: usize) {
        // Join a real unrelated emitting thread before continuing, so the
        // amount/order of noise is controlled without a timeout or sleep.
        std::thread::spawn(move || {
            for sequence in 0..count {
                zeroclaw_log::record!(
                    INFO,
                    zeroclaw_log::Event::new(
                        "bootstrap-capture-control",
                        zeroclaw_log::Action::Note
                    )
                    .with_attrs(serde_json::json!({"capture_noise": sequence})),
                    "unrelated capture control event"
                );
            }
        })
        .join()
        .expect("noise producer joined");
    }

    #[test]
    fn bootstrap_truncation_warn_reaches_the_log_pipeline() {
        assert_bootstrap_warn_capture(0, 0, false, true);
    }

    #[test]
    fn bootstrap_truncation_capture_non_lagged_control() {
        assert_bootstrap_warn_capture(8, 0, false, true);
    }

    #[test]
    fn bootstrap_truncation_capture_lagged_retained_control() {
        assert_bootstrap_warn_capture(64, 0, true, true);
    }

    #[test]
    fn bootstrap_truncation_capture_overwritten_control() {
        assert_bootstrap_warn_capture(0, 64, true, false);
    }

    fn assert_bootstrap_warn_capture(
        before: usize,
        after: usize,
        expect_lagged: bool,
        expect_retained: bool,
    ) {
        // A process-global hook cannot exclude ordinary emitters that do not
        // take the test guard. Isolate this synchronous capture in the current
        // lib-test executable, running only the same named test. No larger ring
        // or deadline can guarantee that an already evicted WARN is retained.
        let test_name = std::thread::current()
            .name()
            .expect("named lib test")
            .to_owned();
        const CHILD: &str = "ZEROCLAW_TEST_BOOTSTRAP_CAPTURE_CHILD";
        if std::env::var(CHILD).as_deref() != Ok(test_name.as_str()) {
            let output =
                std::process::Command::new(std::env::current_exe().expect("lib test executable"))
                    .args(["--exact", &test_name, "--test-threads=1", "--nocapture"])
                    .env(CHILD, &test_name)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .expect("run isolated bootstrap capture");
            assert!(
                output.status.success(),
                "isolated capture failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            print!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        let workspace = tempfile::TempDir::new().expect("tempdir");
        let agents_path = workspace.path().join("AGENTS.md");

        // Hold the writer and broadcast-hook locks while the hook is
        // installed: a parallel test's hook swap or writer init could
        // otherwise drop this frame. The emit path is synchronous, so the
        // frame is in the channel by the time `note_bootstrap_truncation`
        // returns.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let mut witness = tx.subscribe();
        zeroclaw_log::set_broadcast_hook(tx);
        emit_bootstrap_capture_noise(before);

        let warned = note_bootstrap_truncation(
            &agents_path,
            "AGENTS.md",
            BootstrapTruncation {
                retained_chars: 6_000,
                total_chars: 13_985,
            },
            6_000,
        );
        emit_bootstrap_capture_noise(after);
        zeroclaw_log::clear_broadcast_hook();
        assert!(warned, "the first report of this path warns");

        // Other tests in this binary emit events without taking the hook
        // lock, so the channel may hold unrelated frames: find ours by
        // error key and file rather than assuming it is the only frame.
        // A second receiver shares the original cursor. Inspect it without
        // consuming the actual collector, proving lag independently of its loop.
        let first = witness.try_recv();
        let lagged = matches!(
            first,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
        );
        assert_eq!(lagged, expect_lagged, "unexpected control lag: {first:?}");
        let is_ours = |candidate: &serde_json::Value| {
            candidate["attributes"]["error_key"] == "agent.bootstrap_file_truncated"
                && candidate["attributes"]["workspace"] == workspace.path().display().to_string()
        };
        let mut retained = first.as_ref().is_ok_and(is_ours);
        loop {
            match witness.try_recv() {
                Ok(candidate) => retained |= is_ours(&candidate),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        assert_eq!(retained, expect_retained, "control retained-WARN mismatch");
        println!(
            "CAPTURE_CONTROL before={before} after={after} lagged={lagged} retained={retained}"
        );

        let mut frame = None;
        loop {
            let candidate = match rx.try_recv() {
                Ok(candidate) => candidate,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            let attrs = &candidate["attributes"];
            if attrs["error_key"] == "agent.bootstrap_file_truncated"
                && attrs["file"] == "AGENTS.md"
                && attrs["workspace"] == workspace.path().display().to_string()
                && attrs["total_chars"].as_u64() == Some(13_985)
            {
                frame = Some(candidate);
                break;
            }
        }
        if !expect_retained {
            assert!(frame.is_none(), "an overwritten WARN must not be invented");
            return;
        }
        let frame = frame.expect("the bootstrap truncation WARN frame reached the hook");
        assert_eq!(frame["severity_text"], "WARN");
        let attrs = &frame["attributes"];
        assert_eq!(attrs["retained_chars"].as_u64(), Some(6_000));
        assert_eq!(attrs["total_chars"].as_u64(), Some(13_985));
        assert_eq!(attrs["discarded_chars"].as_u64(), Some(7_985));
        assert_eq!(attrs["limit_chars"].as_u64(), Some(6_000));
        assert_eq!(attrs["file"], "AGENTS.md");
        let message = frame["message"].as_str().expect("message present");
        assert!(
            message.contains("per-file cap retained 6000 of 13985 chars"),
            "unexpected message: {message:?}"
        );
    }

    #[test]
    fn identity_zone_truncation_warn_reaches_the_log_pipeline() {
        // Same child-process isolation as assert_bootstrap_warn_capture: the
        // process-global hook cannot exclude ordinary emitters that do not
        // take the test guard.
        let test_name = std::thread::current()
            .name()
            .expect("named lib test")
            .to_owned();
        const CHILD: &str = "ZEROCLAW_TEST_IDENTITY_CAPTURE_CHILD";
        if std::env::var(CHILD).as_deref() != Ok(test_name.as_str()) {
            let output =
                std::process::Command::new(std::env::current_exe().expect("lib test executable"))
                    .args(["--exact", &test_name, "--test-threads=1", "--nocapture"])
                    .env(CHILD, &test_name)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .expect("run isolated identity capture");
            assert!(
                output.status.success(),
                "isolated capture failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            print!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);

        // Control: an assembled prompt inside the budget truncates nothing
        // and must not warn.
        let fits = "## Project Context\n\nSHORT_IDENTITY\n\n## Tools\n\n- **shell**: run\n";
        let finalized = super::finalize_system_prompt(fits.to_string(), 10_000);
        assert_eq!(finalized, fits, "under-budget prompt is returned as-is");

        // Case 1: the budget cuts inside the identity zone — partial loss.
        let zone = format!("## Project Context\n\n{}", "i".repeat(2_000));
        let assembled =
            format!("{zone}\n\n## Tools\n\n- **shell**: run\n\n## Safety\n\n- be safe\n");
        // The measured zone spans through the newline that separates the next
        // section header.
        let total_zone_chars = zone.chars().count() + 1;
        let finalized = super::finalize_system_prompt(assembled.clone(), 900);
        assert!(
            finalized.contains("## Project Context"),
            "partial cut retains the zone head"
        );
        assert!(
            !finalized.contains("## Tools"),
            "tail sections fall to the cut"
        );

        // Case 2: the budget cannot retain the zone at all — full loss.
        let finalized = super::finalize_system_prompt(assembled, 40);
        assert!(
            !finalized.contains("## Project Context"),
            "a below-orientation budget keeps only the orientation prefix"
        );

        zeroclaw_log::clear_broadcast_hook();

        let mut partial = None;
        let mut full = None;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            let attrs = &frame["attributes"];
            if attrs["error_key"] != "agent.system_prompt_identity_truncated" {
                continue;
            }
            assert_eq!(frame["severity_text"], "WARN");
            match attrs["present"].as_bool() {
                Some(true) => partial = Some(frame),
                Some(false) => full = Some(frame),
                other => panic!("unexpected present attr: {other:?}"),
            }
        }

        let partial = partial.expect("partial identity-cut WARN frame reached the hook");
        let attrs = &partial["attributes"];
        assert_eq!(attrs["total_chars"].as_u64(), Some(total_zone_chars as u64));
        let retained = attrs["retained_chars"].as_u64().expect("retained_chars");
        assert!(
            retained > 0 && retained < total_zone_chars as u64,
            "partial cut retains only a prefix of the zone: {retained}"
        );
        assert_eq!(attrs["max_chars"].as_u64(), Some(900));
        assert_eq!(
            attrs["dropped_sections"].as_array().map(Vec::len),
            Some(0),
            "prompts finalized without builder metadata must not guess section names"
        );
        assert_eq!(
            attrs["dropped_sections_unknown"].as_u64(),
            Some(2),
            "the two raw headings after the identity zone are counted"
        );

        let full = full.expect("full identity-loss WARN frame reached the hook");
        let attrs = &full["attributes"];
        assert_eq!(attrs["present"], false);
        assert_eq!(attrs["retained_chars"].as_u64(), Some(0));
        assert_eq!(attrs["total_chars"].as_u64(), Some(total_zone_chars as u64));
        assert_eq!(attrs["max_chars"].as_u64(), Some(40));

        // Case 3 (builder parity): the direct builder assembles the zone the
        // stop-crane measures. An over-budget no-tools prompt must report
        // total_chars equal to the real rendered `## Project Context`
        // section — dropping "\n## Your Task" from POST_IDENTITY_SECTION_MARKERS
        // would extend the measured zone to `## Safety` and break this count.
        let workspace = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(workspace.path().join("AGENTS.md"), "i".repeat(2_000))
            .expect("write AGENTS.md");
        let build = |max_system_prompt_chars: usize| {
            super::build_system_prompt_with_mode_and_autonomy(
                workspace.path(),
                "test-model",
                &[],
                &[],
                None,
                None,
                None,
                false,
                zeroclaw_config::schema::SkillsPromptInjectionMode::default(),
                false,
                max_system_prompt_chars,
                true,
                false,
                None,
            )
        };
        // No-tools layout: the zone directly precedes "## Your Task", then
        // "## Safety". Measure the real section span on an under-budget build.
        let assembled = build(10_000);
        let zone_start = assembled
            .find("## Project Context")
            .expect("project context header");
        let zone_end = assembled[zone_start..]
            .find("\n## ")
            .map_or(assembled.len(), |offset| zone_start + offset + 1);
        let expected_zone_chars = assembled[zone_start..zone_end].chars().count();
        assert!(
            assembled.contains("\n## Your Task"),
            "no-tools layout places Your Task right after the identity zone"
        );

        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);
        let finalized = build(900);
        assert!(
            finalized.contains("## Project Context"),
            "partial cut retains the zone head"
        );
        zeroclaw_log::clear_broadcast_hook();
        let mut builder_cut = None;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            if frame["attributes"]["error_key"] == "agent.system_prompt_identity_truncated" {
                builder_cut = Some(frame);
            }
        }
        let builder_cut = builder_cut.expect("builder identity-cut WARN frame reached the hook");
        let attrs = &builder_cut["attributes"];
        assert_eq!(attrs["present"], true);
        assert_eq!(
            attrs["total_chars"].as_u64(),
            Some(expected_zone_chars as u64),
            "reported zone size must match the real rendered section"
        );
        let retained = attrs["retained_chars"].as_u64().expect("retained_chars");
        assert!(
            retained > 0 && retained < expected_zone_chars as u64,
            "partial cut retains only a prefix of the zone: {retained}"
        );
        assert_eq!(attrs["max_chars"].as_u64(), Some(900));
    }

    #[test]
    fn dropped_sections_warn_reaches_the_log_pipeline() {
        let test_name = std::thread::current()
            .name()
            .expect("named lib test")
            .to_owned();
        const CHILD: &str = "ZEROCLAW_TEST_DROPPED_SECTIONS_CAPTURE_CHILD";
        if std::env::var(CHILD).as_deref() != Ok(test_name.as_str()) {
            let output =
                std::process::Command::new(std::env::current_exe().expect("lib test executable"))
                    .args(["--exact", &test_name, "--test-threads=1", "--nocapture"])
                    .env(CHILD, &test_name)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .expect("run isolated dropped-sections capture");
            assert!(
                output.status.success(),
                "isolated capture failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            print!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);

        let fits = "## Project Context\n\nSHORT_IDENTITY\n\n## Tools\n\n- **shell**: run\n";
        let finalized = super::finalize_system_prompt(fits.to_string(), 10_000);
        assert_eq!(finalized, fits, "under-budget prompt is returned as-is");

        let head = "## Project Context\n\nSHORT_IDENTITY\n\n## Tools\n\n- **shell**: run\n";
        let assembled = format!(
            "{head}\n## Available Skills\n\n{}\n## Workspace\n\n{}\n",
            "- **deploy**: ship it\n".repeat(50),
            "working dir\n".repeat(50),
        );
        let max_chars = head.chars().count() + TIMESTAMP_ORIENTATION.chars().count() + 2;
        let finalized = super::finalize_system_prompt(assembled.clone(), max_chars);
        assert!(
            finalized.contains("## Project Context"),
            "identity survives the cut"
        );
        assert!(finalized.contains("## Tools"), "tools survive the cut");
        assert!(
            !finalized.contains("## Available Skills"),
            "skills fall to the cut"
        );
        assert!(
            !finalized.contains("## Workspace"),
            "workspace falls to the cut"
        );

        zeroclaw_log::clear_broadcast_hook();
        let mut dropped = None;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            assert_ne!(
                frame["attributes"]["error_key"], "agent.system_prompt_identity_truncated",
                "identity survived, so only the dropped-sections warning may fire"
            );
            if frame["attributes"]["error_key"] == "agent.system_prompt_sections_dropped" {
                dropped = Some(frame);
            }
        }
        let dropped = dropped.expect("dropped-sections WARN frame reached the hook");
        assert_eq!(dropped["severity_text"], "WARN");
        let attrs = &dropped["attributes"];
        assert_eq!(
            attrs["dropped_sections"].as_array().map(Vec::len),
            Some(0),
            "raw prompt headings must not become diagnostic section names"
        );
        assert_eq!(
            attrs["dropped_sections_unknown"].as_u64(),
            Some(2),
            "the raw fallback reports how many sections were lost"
        );
        assert!(
            !dropped["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Available Skills"),
            "raw heading text must not enter the warning message"
        );
        assert_eq!(attrs["max_chars"].as_u64(), Some(max_chars as u64));
        assert_eq!(
            attrs["assembled_chars"].as_u64(),
            Some(assembled.chars().count() as u64)
        );
        assert_eq!(
            attrs["cut_sections"].as_array().map(Vec::len),
            Some(0),
            "a boundary cut drops sections whole instead of cutting one short"
        );
        let retained = attrs["retained_chars"].as_u64().expect("retained_chars");
        assert!(retained > 0 && retained < assembled.chars().count() as u64);

        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);
        let identity_assembled = format!(
            "## Project Context\n\n{}\n\n## Tools\n\n- **shell**: run\n",
            "i".repeat(2_000)
        );
        let identity_finalized = super::finalize_system_prompt(identity_assembled, 900);
        assert!(identity_finalized.contains("## Project Context"));
        assert!(!identity_finalized.contains("## Tools"));
        zeroclaw_log::clear_broadcast_hook();
        let mut saw_identity = false;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            if frame["attributes"]["error_key"] == "agent.system_prompt_identity_truncated" {
                saw_identity = true;
            }
            assert_ne!(
                frame["attributes"]["error_key"], "agent.system_prompt_sections_dropped",
                "identity loss is reported by its own warning, without double-firing"
            );
        }
        assert!(
            saw_identity,
            "identity-cut warning must still reach the hook"
        );

        // Case 3: the cut lands inside a section body. Its header survives, so
        // a header-only comparison would stay silent while the entries the
        // section carried disappeared.
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);
        let head = "## Project Context\n\nSHORT_IDENTITY\n\n## Tools\n\n- **shell**: run\n\n## Available Skills\n\n";
        let assembled = format!("{head}{}", "- **deploy**: ship it\n".repeat(50));
        let max_chars = head.chars().count() + TIMESTAMP_ORIENTATION.chars().count() + 5;
        let finalized = super::finalize_system_prompt(assembled.clone(), max_chars);
        assert!(
            finalized.contains("## Available Skills"),
            "the section header survives the cut"
        );
        assert!(
            !finalized.contains("ship it"),
            "the section body falls to the cut"
        );
        zeroclaw_log::clear_broadcast_hook();
        let mut cut = None;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            if frame["attributes"]["error_key"] == "agent.system_prompt_sections_dropped" {
                cut = Some(frame);
            }
        }
        let cut = cut.expect("cut-body WARN frame reached the hook");
        let attrs = &cut["attributes"];
        assert_eq!(
            attrs["dropped_sections"].as_array().map(Vec::len),
            Some(0),
            "no section was dropped whole"
        );
        assert_eq!(
            attrs["cut_sections"].as_array().map(Vec::len),
            Some(0),
            "raw prompt headings must not become diagnostic section names"
        );
        assert_eq!(
            attrs["cut_sections_unknown"].as_u64(),
            Some(1),
            "the cut body is reported as one unidentified section"
        );

        // Case 4: an inline skill instruction contains its own Markdown
        // heading. The direct builder supplies section names and boundaries,
        // so the warning reports the skills section without copying the
        // nested heading into the message or attributes.
        let nested_heading = "SECRET_SKILL_HEADING_XYZ";
        let identity_section = "## Project Context\n\nSHORT_IDENTITY\n\n";
        let tools_section = "## Tools\n\n- **shell**: run\n\n";
        let skills_section = format!(
            "## Available Skills\n\n<available_skills>\n  <skill>\n    <instructions>\n      <instruction>SKILL_PREAMBLE\n## {nested_heading}\n{}\n</instruction>\n    </instructions>\n  </skill>\n</available_skills>\n\n",
            "SKILL_PADDING\n".repeat(40)
        );
        let workspace_section = "## Workspace\n\nWorking directory: `/home/agent/workspace`\n";
        let assembled =
            format!("{identity_section}{tools_section}{skills_section}{workspace_section}");
        let tools_start = identity_section.len();
        let skills_start = tools_start + tools_section.len();
        let skills_end = skills_start + skills_section.len();
        let layout = super::PromptLayout {
            identity_zone: Some((0, identity_section.len())),
            sections: vec![
                super::PromptSectionSpan {
                    name: "tools",
                    start: tools_start,
                    end: skills_start,
                },
                super::PromptSectionSpan {
                    name: "skills",
                    start: skills_start,
                    end: skills_end,
                },
                super::PromptSectionSpan {
                    name: "workspace",
                    start: skills_end,
                    end: assembled.len(),
                },
            ],
        };
        let nested_start = assembled
            .find(&format!("\n## {nested_heading}"))
            .map(|offset| offset + 1)
            .expect("nested heading at a line start");
        let budget =
            assembled[..nested_start].chars().count() + TIMESTAMP_ORIENTATION.chars().count() + 4;

        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);
        let finalized = super::finalize_system_prompt_with_layout(assembled, budget, Some(&layout));
        zeroclaw_log::clear_broadcast_hook();
        assert!(
            finalized.contains("## Available Skills"),
            "the cut lands after the skills header"
        );
        let mut nested_cut = None;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            if frame["attributes"]["error_key"] == "agent.system_prompt_sections_dropped" {
                nested_cut = Some(frame);
            }
        }
        let nested_cut = nested_cut.expect("nested skill cut WARN frame reached the hook");
        let attrs = &nested_cut["attributes"];
        assert_eq!(
            attrs["cut_sections"].as_array().map(|sections| sections
                .iter()
                .filter_map(|section| section.as_str())
                .collect::<Vec<_>>()),
            Some(vec!["skills"]),
            "the builder identifies the skills section"
        );
        assert!(
            attrs["dropped_sections"]
                .as_array()
                .is_some_and(|sections| sections.iter().any(|section| section == "workspace")),
            "later builder sections are still named: {attrs}"
        );
        let message = nested_cut["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("skills (cut short)"),
            "the warning identifies the cut section: {message}"
        );
        assert!(
            !message.contains(nested_heading),
            "prompt text must not enter the warning message: {message}"
        );
        let serialized_attrs = attrs.to_string();
        assert!(
            !serialized_attrs.contains(nested_heading),
            "prompt text must not enter stored attributes: {serialized_attrs}"
        );
    }

    #[test]
    fn identity_zone_bounds_safety_without_tools_and_counts_chars() {
        // Same child-process isolation as identity_zone_truncation_warn_reaches_the_log_pipeline.
        let test_name = std::thread::current()
            .name()
            .expect("named lib test")
            .to_owned();
        const CHILD: &str = "ZEROCLAW_TEST_IDENTITY_NO_TOOLS_CAPTURE_CHILD";
        if std::env::var(CHILD).as_deref() != Ok(test_name.as_str()) {
            let output =
                std::process::Command::new(std::env::current_exe().expect("lib test executable"))
                    .args(["--exact", &test_name, "--test-threads=1", "--nocapture"])
                    .env(CHILD, &test_name)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .expect("run isolated identity capture");
            assert!(
                output.status.success(),
                "isolated capture failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            print!("{}", String::from_utf8_lossy(&output.stdout));
            return;
        }

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);

        // Case 1 (no-tools channel layout): SystemPromptBuilder skips the
        // Tool Honesty/Tools sections when empty and has no "Your Task"
        // section, so `## Safety` directly follows the identity zone. The
        // zone must be bounded by that Safety header, not by the end of the
        // prompt — otherwise cutting a later section reports identity loss
        // that never happened.
        let zone = format!("## Project Context\n\n{}", "i".repeat(2_000));
        let head = format!(
            "## Interaction\n\n- telegram group chat\n\n{zone}\n\n## Safety\n\n- be safe\n"
        );
        let assembled = format!("{head}\n\n## Workspace\n\n{}", "w".repeat(3_000));
        let head_chars = head.chars().count();
        let budget = head_chars + TIMESTAMP_ORIENTATION.chars().count() + 5;
        let finalized = super::finalize_system_prompt(assembled, budget);
        assert!(
            finalized.contains("## Project Context"),
            "identity survives the tail cut"
        );
        assert!(finalized.contains("## Safety"), "safety survives");
        assert!(
            !finalized.contains("## Workspace"),
            "the workspace tail falls to the cut"
        );
        zeroclaw_log::clear_broadcast_hook();
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            assert_ne!(
                frame["attributes"]["error_key"], "agent.system_prompt_identity_truncated",
                "identity survived, so no truncation warning may fire"
            );
        }

        // Case 2 (char-exact counts): a non-ASCII identity must report zone
        // sizes in Unicode scalar values, the same unit as the budget — not
        // in UTF-8 bytes.
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        zeroclaw_log::set_broadcast_hook(tx);
        let wide_zone = format!("## Project Context\n\n{}", "界".repeat(1_000));
        let assembled_wide = format!("{wide_zone}\n\n## Tools\n\n- **shell**: run\n");
        let expected_total = wide_zone.chars().count() + 1;
        let expected_bytes = wide_zone.len() + 1;
        let finalized_wide = super::finalize_system_prompt(assembled_wide, 700);
        assert!(
            finalized_wide.contains("## Project Context"),
            "partial cut retains the zone head"
        );
        zeroclaw_log::clear_broadcast_hook();
        let mut partial = None;
        loop {
            let frame = match rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    tokio::sync::broadcast::error::TryRecvError::Empty
                    | tokio::sync::broadcast::error::TryRecvError::Closed,
                ) => break,
            };
            if frame["attributes"]["error_key"] == "agent.system_prompt_identity_truncated" {
                partial = Some(frame);
            }
        }
        let partial = partial.expect("partial identity-cut WARN frame reached the hook");
        let attrs = &partial["attributes"];
        assert_eq!(attrs["total_chars"].as_u64(), Some(expected_total as u64));
        assert_ne!(
            attrs["total_chars"].as_u64(),
            Some(expected_bytes as u64),
            "byte counts would triple this mostly-CJK zone; chars and bytes must differ here"
        );
        let retained = attrs["retained_chars"].as_u64().expect("retained_chars");
        assert!(
            retained > 0 && retained < expected_total as u64,
            "partial cut retains only a prefix of the zone: {retained}"
        );
    }

    #[test]
    fn final_prompt_budget_preserves_orientation_priority_at_boundaries() {
        let oversized = "界".repeat(400);
        let orientation_chars = TIMESTAMP_ORIENTATION.chars().count();
        let reserved = orientation_chars;

        assert_eq!(
            super::finalize_system_prompt(oversized.clone(), reserved - 1),
            TIMESTAMP_ORIENTATION
                .chars()
                .take(reserved - 1)
                .collect::<String>()
        );
        assert_eq!(
            super::finalize_system_prompt(oversized.clone(), orientation_chars),
            TIMESTAMP_ORIENTATION
        );
        assert_eq!(
            super::finalize_system_prompt(oversized, 3),
            TIMESTAMP_ORIENTATION.chars().take(3).collect::<String>()
        );
        assert_eq!(super::finalize_system_prompt("界TAIL".into(), 0), "界TAIL");
    }

    #[test]
    fn full_autonomy_authorization_lists_only_registered_power_tools() {
        let tools = [("shell", "Run a shell command")];
        let prompt = build_with_autonomy(&tools, AutonomyLevel::Full);
        let auth_section = prompt
            .split("## Tool Authorization")
            .nth(1)
            .expect("Tool Authorization section present");
        let auth_section = auth_section.split("## ").next().unwrap_or(auth_section);
        assert!(auth_section.contains("shell"));
        assert!(
            !auth_section.contains("file_write"),
            "file_write should not be named when it isn't registered"
        );
        assert!(
            !auth_section.contains("file_edit"),
            "file_edit should not be named when it isn't registered"
        );
    }

    #[test]
    fn non_full_autonomy_skips_tool_authorization_block() {
        let tools = [("shell", "Run a shell command")];
        for level in [AutonomyLevel::Supervised, AutonomyLevel::ReadOnly] {
            let prompt = build_with_autonomy(&tools, level);
            assert!(
                !prompt.contains("## Tool Authorization"),
                "Tool Authorization should not appear at {level:?} autonomy"
            );
        }
    }

    #[test]
    fn full_autonomy_skips_block_when_no_power_tools_registered() {
        let tools = [("file_read", "Read a file"), ("calculator", "Math")];
        let prompt = build_with_autonomy(&tools, AutonomyLevel::Full);
        assert!(
            !prompt.contains("## Tool Authorization"),
            "Tool Authorization should be skipped when no power tools (shell/file_write/file_edit) are registered"
        );
    }

    #[test]
    fn full_autonomy_prompt_names_exact_always_ask_exception() {
        let tools = [("shell", "Run a shell command")];
        let prompt = build_with_profile(&tools, AutonomyLevel::Full, &["shell"]);
        assert!(
            prompt.contains("always_ask"),
            "Full prompt must mention the always_ask exception"
        );
        assert!(
            prompt.contains("shell"),
            "exact always_ask entry must be named"
        );
        assert!(
            !prompt.contains("Full autonomy removes the approval prompt"),
            "must not claim Full unconditionally removes prompts"
        );
        assert!(
            prompt.contains("fail closed") || prompt.contains("fails closed"),
            "must describe fail-closed behavior when no approver is present"
        );
    }

    #[test]
    fn full_autonomy_prompt_names_wildcard_always_ask_exception() {
        let tools = [("shell", "Run a shell command")];
        let prompt = build_with_profile(&tools, AutonomyLevel::Full, &["*"]);
        assert!(
            prompt.contains("`always_ask` is set to `*`"),
            "wildcard always_ask must be described as covering every tool"
        );
        assert!(
            !prompt.contains("Full autonomy removes the approval prompt"),
            "must not claim Full unconditionally removes prompts"
        );
    }
}

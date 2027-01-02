//! Interactive approval workflow for supervised mode.
//! Provides a pre-execution hook that prompts the user before tool calls,
//! with session-scoped "Always" allowlists and audit logging.

use crate::security::AutonomyLevel;
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::io::BufReader;
use std::io::{self, BufRead, Write};
use zeroclaw_config::schema::RiskProfileConfig;

// ── Types ────────────────────────────────────────────────────────

/// A request to approve a tool call before execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub tool_name: String,
    pub arguments: serde_json::Value,
}

/// The user's response to an approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalResponse {
    /// Execute this one call.
    Yes,
    /// Deny this call.
    No,
    /// Execute and add tool to session-scoped allowlist.
    Always,
    /// Skip execution; return this as the tool result instead.
    #[serde(rename = "replace_with")]
    ReplaceWith(String),
}

/// Maximum length of an operator-supplied `DenyWithEdit` / `ReplaceWith`
/// replacement, in bytes. The replacement is operator-authored but still
/// untrusted input that becomes a tool result fed back to the model — cap it
/// so a runaway paste can't blow up the context window.
pub const MAX_REPLACEMENT_LEN: usize = 64 * 1024;

/// Sanitize an operator-supplied tool-result replacement before it is fed back
/// to the model: drop control characters (except `\n`, `\r`, `\t`) that could
/// corrupt rendering or smuggle terminal escapes, and truncate to
/// [`MAX_REPLACEMENT_LEN`] on a char boundary.
#[must_use]
pub fn sanitize_tool_replacement(replacement: &str) -> String {
    let cleaned: String = replacement
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect();
    if cleaned.len() <= MAX_REPLACEMENT_LEN {
        return cleaned;
    }
    let mut end = MAX_REPLACEMENT_LEN;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    // The loop leaves `end` on a char boundary, so the split always succeeds;
    // were it ever to fail, returning nothing keeps the bound.
    cleaned
        .split_at_checked(end)
        .map_or_else(String::new, |(head, _)| head.to_string())
}

/// A single audit log entry for an approval decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalLogEntry {
    pub timestamp: String,
    pub tool_name: String,
    pub arguments_summary: String,
    pub decision: ApprovalResponse,
    pub channel: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalRequirement {
    Prompt,
    Approved,
    NotRequired,
}

// ── ApprovalManager ──────────────────────────────────────────────

pub struct ApprovalManager {
    /// Tools that never need approval (from config).
    auto_approve: HashSet<String>,
    /// Tools that always need approval, ignoring session allowlist.
    always_ask: HashSet<String>,
    /// `always_ask` entries inherited from bounded delegation callers.
    caller_always_ask: HashSet<String>,
    /// Autonomy level from config.
    autonomy_level: AutonomyLevel,
    /// When `true`, tools that would require interactive approval are
    /// auto-denied instead. Used for channel-driven (non-CLI) runs.
    non_interactive: bool,
    /// When `true`, shell calls in non-interactive mode still enter the outer
    /// approval flow because a real client approval channel exists.
    non_interactive_shell_requires_approval: bool,
    /// Whether a tool-level approval may satisfy the hidden command-specific
    /// approval input consumed by command tools.
    propagate_runtime_command_approval: bool,
    /// Session-scoped allowlist built from "Always" responses.
    session_allowlist: Mutex<HashMap<String, Option<u64>>>,
    /// Audit trail of approval decisions.
    audit_log: Mutex<Vec<ApprovalLogEntry>>,
    /// Per-value character limit for approval prompts, from the risk profile.
    preview_chars: usize,
}

fn lists_tool(entries: &HashSet<String>, tool_name: &str) -> bool {
    entries.contains("*") || entries.contains(tool_name)
}

fn normalized_always_ask(entries: &[String]) -> HashSet<String> {
    entries
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

impl ApprovalManager {
    /// Create an interactive (CLI) approval manager from a risk profile.
    pub fn from_risk_profile(risk_profile: &RiskProfileConfig) -> Self {
        Self {
            auto_approve: risk_profile.auto_approve.iter().cloned().collect(),
            always_ask: normalized_always_ask(&risk_profile.always_ask),
            caller_always_ask: HashSet::new(),
            autonomy_level: risk_profile.level,
            non_interactive: false,
            non_interactive_shell_requires_approval: false,
            propagate_runtime_command_approval: true,
            session_allowlist: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            preview_chars: risk_profile.approval_preview_chars,
        }
    }

    pub fn for_non_interactive(risk_profile: &RiskProfileConfig) -> Self {
        Self {
            auto_approve: risk_profile.auto_approve.iter().cloned().collect(),
            always_ask: normalized_always_ask(&risk_profile.always_ask),
            caller_always_ask: HashSet::new(),
            autonomy_level: risk_profile.level,
            non_interactive: true,
            non_interactive_shell_requires_approval: false,
            propagate_runtime_command_approval: true,
            session_allowlist: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            preview_chars: risk_profile.approval_preview_chars,
        }
    }

    /// Create a non-interactive manager for a bounded delegated child.
    ///
    /// The target profile decides whether the child may invoke a tool, but it
    /// cannot grant command-specific approval to caller-owned command tools.
    pub fn for_bounded_non_interactive(
        risk_profile: &RiskProfileConfig,
        caller_always_ask: &[String],
    ) -> Self {
        Self {
            caller_always_ask: normalized_always_ask(caller_always_ask),
            propagate_runtime_command_approval: false,
            ..Self::for_non_interactive(risk_profile)
        }
    }

    pub fn for_non_interactive_backchannel(risk_profile: &RiskProfileConfig) -> Self {
        Self {
            auto_approve: risk_profile.auto_approve.iter().cloned().collect(),
            always_ask: normalized_always_ask(&risk_profile.always_ask),
            caller_always_ask: HashSet::new(),
            autonomy_level: risk_profile.level,
            non_interactive: true,
            non_interactive_shell_requires_approval: true,
            propagate_runtime_command_approval: true,
            session_allowlist: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            preview_chars: risk_profile.approval_preview_chars,
        }
    }

    /// Derive a manager for a different agent's risk profile while preserving
    /// THIS manager's interactivity mode. Used when a delegated execution (an
    /// SOP step naming a different agent) must run under the delegate agent's
    /// own approval policy without losing an operator approval route the
    /// current surface provides: an interactive parent stays interactive, a
    /// back-channel parent keeps routing shell approvals through the client
    /// channel, and a plain non-interactive parent stays auto-deny. Policy
    /// sets (`auto_approve` / `always_ask` / autonomy level) come entirely
    /// from `risk_profile`; the session allowlist and audit trail start
    /// fresh — "Always" grants to one agent never transfer to another.
    pub fn derive_for_risk_profile(&self, risk_profile: &RiskProfileConfig) -> Self {
        Self {
            auto_approve: risk_profile.auto_approve.iter().cloned().collect(),
            always_ask: normalized_always_ask(&risk_profile.always_ask),
            caller_always_ask: self.caller_always_ask.clone(),
            autonomy_level: risk_profile.level,
            non_interactive: self.non_interactive,
            non_interactive_shell_requires_approval: self.non_interactive_shell_requires_approval,
            propagate_runtime_command_approval: self.propagate_runtime_command_approval,
            session_allowlist: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            preview_chars: risk_profile.approval_preview_chars,
        }
    }

    /// Create a fresh turn-scoped manager while preserving this manager's
    /// policy and interactivity mode. Mutable session state never crosses a
    /// channel turn: an `Always` grant and its audit entries belong only to
    /// the turn that received them.
    pub fn for_new_turn(&self) -> Self {
        Self {
            auto_approve: self.auto_approve.clone(),
            always_ask: self.always_ask.clone(),
            caller_always_ask: self.caller_always_ask.clone(),
            autonomy_level: self.autonomy_level,
            non_interactive: self.non_interactive,
            non_interactive_shell_requires_approval: self.non_interactive_shell_requires_approval,
            propagate_runtime_command_approval: self.propagate_runtime_command_approval,
            session_allowlist: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            preview_chars: self.preview_chars,
        }
    }

    /// Returns `true` when this manager operates in non-interactive mode
    /// (i.e. for channel-driven runs where no operator can approve).
    pub fn is_non_interactive(&self) -> bool {
        self.non_interactive
    }

    pub fn propagates_runtime_command_approval(&self) -> bool {
        self.propagate_runtime_command_approval
    }

    /// Whether `tool_name` proceeds without a prompt only because the profile
    /// lists it in `auto_approve`. That lets the tool itself run, but nobody
    /// approved the command it carries, so callers must not forward it as a
    /// runtime command approval.
    pub fn is_auto_approved_by_policy(&self, tool_name: &str) -> bool {
        self.autonomy_level != AutonomyLevel::Full
            && self.approval_requirement(tool_name) == ApprovalRequirement::Approved
            && (self.auto_approve.contains("*") || self.auto_approve.contains(tool_name))
    }

    /// The autonomy level this manager enforces. Prompt rendering reads the
    /// same policy the execution gate consults so the two cannot diverge.
    pub fn autonomy_level(&self) -> AutonomyLevel {
        self.autonomy_level
    }

    /// Tools that still require approval even under Full autonomy, in
    /// deterministic (sorted) order so rendered prompt text is stable.
    /// The manager stores these as a set because enforcement is order-blind;
    /// prompts need a stable ordering instead.
    pub fn always_ask_tools(&self) -> Vec<String> {
        let mut tools: Vec<String> = self
            .always_ask
            .union(&self.caller_always_ask)
            .cloned()
            .collect();
        tools.sort();
        tools
    }

    fn always_asks(&self, tool_name: &str) -> bool {
        lists_tool(&self.always_ask, tool_name) || lists_tool(&self.caller_always_ask, tool_name)
    }

    /// Check whether a tool call requires interactive approval.
    /// Returns `true` if the call needs a prompt, `false` if it can proceed.
    pub fn needs_approval(&self, tool_name: &str) -> bool {
        self.approval_requirement(tool_name) == ApprovalRequirement::Prompt
    }

    pub fn approval_requirement(&self, tool_name: &str) -> ApprovalRequirement {
        self.approval_requirement_for_revision(tool_name, None)
    }

    /// Only a session grant is definition-specific. Configured policy keeps
    /// its usual precedence, including explicit always-ask rules.
    pub fn approval_requirement_for_revision(
        &self,
        tool_name: &str,
        revision: Option<u64>,
    ) -> ApprovalRequirement {
        // ReadOnly still runs read tools, so a caller limit must apply first.
        if lists_tool(&self.caller_always_ask, tool_name) {
            return ApprovalRequirement::Prompt;
        }

        // ReadOnly blocks everything — handled elsewhere; no prompt needed.
        if self.autonomy_level == AutonomyLevel::ReadOnly {
            return ApprovalRequirement::NotRequired;
        }

        // always_ask overrides everything, including Full autonomy — an operator
        // who explicitly lists a tool here wants a prompt regardless of level.
        if self.always_asks(tool_name) {
            return ApprovalRequirement::Prompt;
        }

        // Full autonomy auto-approves only tools that are not always_ask.
        if self.autonomy_level == AutonomyLevel::Full {
            return ApprovalRequirement::Approved;
        }

        if self.non_interactive
            && tool_name == "shell"
            && !self.non_interactive_shell_requires_approval
        {
            return ApprovalRequirement::NotRequired;
        }

        // auto_approve skips the prompt.
        if self.auto_approve.contains("*") || self.auto_approve.contains(tool_name) {
            return ApprovalRequirement::Approved;
        }

        // Session allowlist (from prior "Always" responses).
        let allowlist = self.session_allowlist.lock();
        if allowlist.get(tool_name) == Some(&revision) {
            return ApprovalRequirement::Approved;
        }

        // Default: supervised mode requires approval.
        ApprovalRequirement::Prompt
    }

    /// Whether an approval channel that explicitly reports no approval support
    /// may hand a shell call back to the shell tool's own policy checks.
    ///
    /// This is intentionally narrower than `Prompt`: explicit `always_ask`
    /// policy must remain fail-closed when no operator can answer.
    pub fn unsupported_backchannel_may_fall_back(&self, tool_name: &str) -> bool {
        self.non_interactive
            && self.non_interactive_shell_requires_approval
            && tool_name == "shell"
            && !self.always_asks(tool_name)
            && self.approval_requirement(tool_name) == ApprovalRequirement::Prompt
    }

    /// Record an approval decision and update session state.
    pub fn record_decision(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        decision: &ApprovalResponse,
        channel: &str,
    ) {
        self.record_decision_for_revision(tool_name, args, decision, channel, None);
    }

    /// Record the revision captured before waiting for the operator.
    pub fn record_decision_for_revision(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        decision: &ApprovalResponse,
        channel: &str,
        revision: Option<u64>,
    ) {
        // If "Always", add to session allowlist.
        if *decision == ApprovalResponse::Always {
            let mut allowlist = self.session_allowlist.lock();
            allowlist.insert(tool_name.to_string(), revision);
        }

        // Append to audit log.
        let summary = summarize_args(args);
        let entry = ApprovalLogEntry {
            timestamp: Utc::now().to_rfc3339(),
            tool_name: tool_name.to_string(),
            arguments_summary: summary,
            decision: decision.clone(),
            channel: channel.to_string(),
        };
        let mut log = self.audit_log.lock();
        log.push(entry);
    }

    /// Get a snapshot of the audit log.
    pub fn audit_log(&self) -> Vec<ApprovalLogEntry> {
        self.audit_log.lock().clone()
    }

    /// Get the current session allowlist.
    pub fn session_allowlist(&self) -> HashSet<String> {
        self.session_allowlist.lock().keys().cloned().collect()
    }

    /// Prompt the user on the CLI and return their decision.
    /// EOF or a read error means no operator decision was available.
    /// Only called for interactive (CLI) managers. Non-interactive managers
    /// auto-deny in the tool-call loop before reaching this point.
    pub fn prompt_cli(&self, request: &ApprovalRequest) -> io::Result<ApprovalResponse> {
        prompt_cli_interactive(request)
    }

    /// Summarize tool arguments for a channel approval prompt, truncating each
    /// value at the risk profile's `approval_preview_chars`.
    pub fn preview_args(&self, args: &serde_json::Value) -> String {
        summarize_args_with_limit(args, self.preview_chars)
    }

    /// Ask for a single-use confirmation without offering or recording an
    /// "always" decision. Used for operations whose exact payload must be
    /// confirmed every time, independent of the ordinary tool allowlist.
    pub fn prompt_cli_once(&self, title: &str, details: &str) -> bool {
        eprintln!();
        eprintln!("🔐 {title}");
        eprintln!("{details}");
        eprint!(
            "{}",
            zeroclaw_i18n::get_required_cli_string("cli-approval-prompt-yesno")
        );
        let _ = io::stderr().flush();
        read_cli_approval_line()
            .map(|line| matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
            .unwrap_or(false)
    }
}

// ── CLI prompt ───────────────────────────────────────────────────

/// Display the approval prompt and read user input from the controlling
/// terminal when available, falling back to stdin otherwise.
fn prompt_cli_interactive(request: &ApprovalRequest) -> io::Result<ApprovalResponse> {
    let summary = summarize_args(&request.arguments);
    let tool_args = [("tool", request.tool_name.as_str())];
    eprintln!();
    eprintln!(
        "{}",
        zeroclaw_i18n::get_required_cli_string_with_args("cli-approval-request", &tool_args)
    );
    eprintln!("   {summary}");
    eprint!(
        "{}",
        zeroclaw_i18n::get_required_cli_string_with_args("cli-approval-prompt", &tool_args)
    );
    let _ = io::stderr().flush();

    let line = read_cli_approval_line()?;
    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "approval input ended without an operator decision",
        ));
    }

    Ok(parse_cli_approval_response(&line))
}

fn parse_cli_approval_response(line: &str) -> ApprovalResponse {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalResponse::Yes,
        "a" | "always" => ApprovalResponse::Always,
        _ => ApprovalResponse::No,
    }
}

#[cfg(unix)]
fn read_cli_approval_line() -> io::Result<String> {
    read_cli_approval_line_with(
        || std::fs::File::open("/dev/tty").map(BufReader::new),
        read_stdin_approval_line,
    )
}

#[cfg(unix)]
fn read_cli_approval_line_with<Tty, OpenTty, ReadStdin>(
    open_tty: OpenTty,
    read_stdin: ReadStdin,
) -> io::Result<String>
where
    Tty: BufRead,
    OpenTty: FnOnce() -> io::Result<Tty>,
    ReadStdin: FnOnce() -> io::Result<String>,
{
    match open_tty() {
        Ok(tty) => read_approval_line_from(tty),
        Err(_) => read_stdin(),
    }
}

#[cfg(not(unix))]
fn read_cli_approval_line() -> io::Result<String> {
    read_stdin_approval_line()
}

fn read_stdin_approval_line() -> io::Result<String> {
    let stdin = io::stdin();
    read_approval_line_from(stdin.lock())
}

fn read_approval_line_from<R: BufRead>(mut reader: R) -> io::Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line)
}

pub fn summarize_args(args: &serde_json::Value) -> String {
    let limit = if args.is_object() {
        zeroclaw_config::schema::DEFAULT_APPROVAL_PREVIEW_CHARS
    } else {
        120
    };
    summarize_args_with_limit(args, limit)
}

fn summarize_args_with_limit(args: &serde_json::Value, max_chars: usize) -> String {
    match args {
        serde_json::Value::Object(map) => {
            let mut parts: Vec<String> = Vec::with_capacity(map.len());

            // Prioritize "path" (used by file_write/file_edit etc.) so approval
            // popups and audit logs always surface the target file first.
            if let Some(v) = map.get("path") {
                let val = if looks_like_secret_key("path") {
                    "[redacted]".to_string()
                } else {
                    match v {
                        serde_json::Value::String(s) => truncate_for_summary(s, max_chars),
                        other => {
                            let s = other.to_string();
                            truncate_for_summary(&s, max_chars)
                        }
                    }
                };
                parts.push(format!("path: {val}"));
            }

            for (k, v) in map.iter() {
                if k == "path" {
                    continue;
                }
                let val = if looks_like_secret_key(k) {
                    "[redacted]".to_string()
                } else {
                    match v {
                        serde_json::Value::String(s) => truncate_for_summary(s, max_chars),
                        other => {
                            let s = other.to_string();
                            truncate_for_summary(&s, max_chars)
                        }
                    }
                };
                parts.push(format!("{k}: {val}"));
            }
            parts.join(", ")
        }
        other => {
            let s = other.to_string();
            truncate_for_summary(&s, max_chars)
        }
    }
}

pub use zeroclaw_infra::redact::looks_like_secret_key;

fn truncate_for_summary(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        input.to_string()
    }
}

// ── Tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::schema::RiskProfileConfig;

    #[test]
    fn sanitize_replacement_strips_control_chars_keeps_whitespace() {
        let dirty = "ok\u{0007}line\nnext\ttab\u{001b}[31m";
        let clean = sanitize_tool_replacement(dirty);
        assert_eq!(clean, "okline\nnext\ttab[31m");
    }

    #[test]
    fn sanitize_replacement_truncates_on_char_boundary() {
        let big = "é".repeat(MAX_REPLACEMENT_LEN); // 2 bytes each
        let clean = sanitize_tool_replacement(&big);
        assert!(clean.len() <= MAX_REPLACEMENT_LEN);
        // Truncation must land on a char boundary (no panic, valid UTF-8).
        assert!(clean.chars().all(|c| c == 'é'));
    }

    fn supervised_config() -> RiskProfileConfig {
        RiskProfileConfig {
            level: AutonomyLevel::Supervised,
            auto_approve: vec!["file_read".into(), "memory_recall".into()],
            always_ask: vec!["shell".into()],
            ..RiskProfileConfig::default()
        }
    }

    fn full_config() -> RiskProfileConfig {
        RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        }
    }

    // ── CLI prompt input ────────────────────────────────────

    #[test]
    fn cli_approval_parser_accepts_yes_and_always() {
        assert_eq!(parse_cli_approval_response("y\n"), ApprovalResponse::Yes);
        assert_eq!(parse_cli_approval_response("YES\n"), ApprovalResponse::Yes);
        assert_eq!(
            parse_cli_approval_response(" always \n"),
            ApprovalResponse::Always
        );
        assert_eq!(
            parse_cli_approval_response("A\r\n"),
            ApprovalResponse::Always
        );
    }

    #[test]
    fn cli_approval_parser_denies_empty_eof_and_unknown_input() {
        assert_eq!(parse_cli_approval_response(""), ApprovalResponse::No);
        assert_eq!(parse_cli_approval_response("\n"), ApprovalResponse::No);
        assert_eq!(parse_cli_approval_response("maybe\n"), ApprovalResponse::No);
        assert_eq!(parse_cli_approval_response("[Y]\n"), ApprovalResponse::No);
    }

    #[test]
    fn approval_line_reader_preserves_existing_stdin_eof_semantics() {
        let line = read_approval_line_from(std::io::Cursor::new("yes\n")).unwrap();
        assert_eq!(line, "yes\n");

        let eof = read_approval_line_from(std::io::Cursor::new(Vec::<u8>::new())).unwrap();
        assert_eq!(eof, "");
        assert_eq!(parse_cli_approval_response(&eof), ApprovalResponse::No);
    }

    #[cfg(unix)]
    #[test]
    fn cli_approval_reader_prefers_tty_over_stdin_eof() {
        let line =
            read_cli_approval_line_with(|| Ok(std::io::Cursor::new("yes\n")), || Ok(String::new()))
                .unwrap();

        assert_eq!(line, "yes\n");
        assert_eq!(parse_cli_approval_response(&line), ApprovalResponse::Yes);
    }

    #[cfg(unix)]
    #[test]
    fn cli_approval_reader_falls_back_to_stdin_when_tty_unavailable() {
        let line = read_cli_approval_line_with(
            || -> io::Result<std::io::Cursor<&'static str>> {
                Err(io::Error::new(io::ErrorKind::NotFound, "no tty"))
            },
            || Ok("always\n".to_string()),
        )
        .unwrap();

        assert_eq!(line, "always\n");
        assert_eq!(parse_cli_approval_response(&line), ApprovalResponse::Always);
    }

    #[cfg(unix)]
    #[test]
    fn cli_approval_reader_tty_read_error_fails_without_stdin_fallback() {
        struct FailingReader;

        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "tty read"))
            }
        }

        let result = read_cli_approval_line_with(
            || Ok(std::io::BufReader::new(FailingReader)),
            || panic!("stdin fallback should not run after tty read errors"),
        );

        assert!(result.is_err());
    }

    // ── needs_approval ───────────────────────────────────────

    #[test]
    fn auto_approve_tools_skip_prompt() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        assert!(!mgr.needs_approval("file_read"));
        assert!(!mgr.needs_approval("memory_recall"));
    }

    #[test]
    fn always_ask_tools_always_prompt() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        assert!(mgr.needs_approval("shell"));
    }

    #[test]
    fn unknown_tool_needs_approval_in_supervised() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        assert!(mgr.needs_approval("file_write"));
        assert!(mgr.needs_approval("http_request"));
    }

    #[test]
    fn full_autonomy_never_prompts() {
        let mgr = ApprovalManager::from_risk_profile(&full_config());
        assert!(!mgr.needs_approval("shell"));
        assert!(!mgr.needs_approval("file_write"));
        assert!(!mgr.needs_approval("anything"));
    }

    #[test]
    fn full_autonomy_prompts_for_always_ask_tool() {
        // always_ask must survive Full autonomy: an operator who explicitly
        // lists a tool wants a prompt regardless of autonomy level.
        let mgr = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            level: AutonomyLevel::Full,
            always_ask: vec![" shell ".into(), "shell".into(), "   ".into()],
            ..RiskProfileConfig::default()
        });
        assert!(
            mgr.needs_approval("shell"),
            "always_ask tool must prompt even under Full autonomy"
        );
        // an uncovered tool is still auto-approved
        assert!(
            !mgr.needs_approval("file_write"),
            "uncovered tool should be auto-approved under Full autonomy"
        );
        assert_eq!(
            mgr.always_ask_tools(),
            vec!["shell"],
            "prompt rendering must receive the same canonical entry as enforcement"
        );
    }

    #[test]
    fn full_autonomy_wildcard_always_ask_prompts_for_everything() {
        let mgr = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            level: AutonomyLevel::Full,
            always_ask: vec![" * ".into()],
            ..RiskProfileConfig::default()
        });
        assert!(mgr.needs_approval("shell"));
        assert!(mgr.needs_approval("file_write"));
        assert!(mgr.needs_approval("anything"));
    }

    #[test]
    fn full_autonomy_always_ask_wins_over_auto_approve() {
        // If a tool is in both auto_approve and always_ask, always_ask wins.
        let mgr = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            level: AutonomyLevel::Full,
            auto_approve: vec!["shell".into()],
            always_ask: vec!["shell".into()],
            ..RiskProfileConfig::default()
        });
        assert!(
            mgr.needs_approval("shell"),
            "always_ask must win over auto_approve even under Full autonomy"
        );
    }

    #[test]
    fn read_only_still_not_required_even_with_always_ask() {
        // ReadOnly blocks execution elsewhere; always_ask does not change that.
        let mgr = ApprovalManager::from_risk_profile(&RiskProfileConfig {
            level: AutonomyLevel::ReadOnly,
            always_ask: vec!["shell".into()],
            ..RiskProfileConfig::default()
        });
        assert_eq!(
            mgr.approval_requirement("shell"),
            ApprovalRequirement::NotRequired
        );
    }

    #[test]
    fn readonly_never_prompts() {
        let config = RiskProfileConfig {
            level: AutonomyLevel::ReadOnly,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::from_risk_profile(&config);
        assert!(!mgr.needs_approval("shell"));
    }

    // ── session allowlist ────────────────────────────────────

    #[test]
    fn always_response_adds_to_session_allowlist() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        assert!(mgr.needs_approval("file_write"));

        mgr.record_decision(
            "file_write",
            &serde_json::json!({"path": "test.txt"}),
            &ApprovalResponse::Always,
            "cli",
        );

        // Now file_write should be in session allowlist.
        assert!(!mgr.needs_approval("file_write"));
    }

    #[test]
    fn session_grant_only_matches_the_approved_definition() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        let args = serde_json::json!({});
        for name in ["demo__list", "demo__fetch", "shell"] {
            mgr.record_decision_for_revision(
                name,
                &args,
                &ApprovalResponse::Always,
                "cli",
                Some(1),
            );
        }
        let requirement = |name, rev| mgr.approval_requirement_for_revision(name, rev);
        assert_eq!(
            requirement("demo__list", Some(1)),
            ApprovalRequirement::Approved
        );
        assert_eq!(
            requirement("demo__list", Some(2)),
            ApprovalRequirement::Prompt
        );
        assert_eq!(requirement("demo__list", None), ApprovalRequirement::Prompt);
        assert_eq!(
            requirement("demo__fetch", Some(1)),
            ApprovalRequirement::Approved
        );
        assert_eq!(requirement("shell", Some(1)), ApprovalRequirement::Prompt);
        mgr.record_decision_for_revision(
            "demo__list",
            &args,
            &ApprovalResponse::Always,
            "cli",
            Some(2),
        );
        assert_eq!(
            requirement("demo__list", Some(1)),
            ApprovalRequirement::Prompt
        );
        assert_eq!(
            requirement("demo__list", Some(2)),
            ApprovalRequirement::Approved
        );
    }

    #[test]
    fn always_ask_overrides_session_allowlist() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());

        // Even after "Always" for shell, it should still prompt.
        mgr.record_decision(
            "shell",
            &serde_json::json!({"command": "ls"}),
            &ApprovalResponse::Always,
            "cli",
        );

        // shell is in always_ask, so it still needs approval.
        assert!(mgr.needs_approval("shell"));
    }

    #[test]
    fn fresh_turn_resets_session_state_but_preserves_policy() {
        let mgr = ApprovalManager::for_non_interactive_backchannel(&supervised_config());
        mgr.record_decision(
            "file_write",
            &serde_json::json!({"path": "test.txt"}),
            &ApprovalResponse::Always,
            "channel",
        );

        let fresh = mgr.for_new_turn();

        assert!(fresh.is_non_interactive());
        assert_eq!(
            fresh.approval_requirement("file_read"),
            ApprovalRequirement::Approved,
            "configured auto-approval must survive a fresh turn"
        );
        assert_eq!(
            fresh.approval_requirement("shell"),
            ApprovalRequirement::Prompt,
            "configured always-ask policy must survive a fresh turn"
        );
        assert!(
            fresh.needs_approval("file_write"),
            "an Always grant must not cross into another turn"
        );
        assert!(fresh.session_allowlist().is_empty());
        assert!(fresh.audit_log().is_empty());
        assert!(fresh.propagates_runtime_command_approval());

        let bounded = ApprovalManager::for_bounded_non_interactive(&supervised_config(), &[]);
        assert!(!bounded.for_new_turn().propagates_runtime_command_approval());
    }

    #[test]
    fn yes_response_does_not_add_to_allowlist() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        mgr.record_decision(
            "file_write",
            &serde_json::json!({}),
            &ApprovalResponse::Yes,
            "cli",
        );
        assert!(mgr.needs_approval("file_write"));
    }

    // ── audit log ────────────────────────────────────────────

    #[test]
    fn audit_log_records_decisions() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());

        mgr.record_decision(
            "shell",
            &serde_json::json!({"command": "rm -rf ./build/"}),
            &ApprovalResponse::No,
            "cli",
        );
        mgr.record_decision(
            "file_write",
            &serde_json::json!({"path": "out.txt", "content": "hello"}),
            &ApprovalResponse::Yes,
            "cli",
        );

        let log = mgr.audit_log();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].tool_name, "shell");
        assert_eq!(log[0].decision, ApprovalResponse::No);
        assert_eq!(log[1].tool_name, "file_write");
        assert_eq!(log[1].decision, ApprovalResponse::Yes);
    }

    #[test]
    fn audit_log_contains_timestamp_and_channel() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        mgr.record_decision(
            "shell",
            &serde_json::json!({"command": "ls"}),
            &ApprovalResponse::Yes,
            "telegram",
        );

        let log = mgr.audit_log();
        assert_eq!(log.len(), 1);
        assert_ne!(log[0].timestamp, "");
        assert_eq!(log[0].channel, "telegram");
    }

    // ── summarize_args ───────────────────────────────────────

    #[test]
    pub fn summarize_args_object() {
        let args = serde_json::json!({"command": "ls -la", "cwd": "/tmp"});
        let summary = summarize_args(&args);
        assert!(summary.contains("command: ls -la"));
        assert!(summary.contains("cwd: /tmp"));
    }

    #[test]
    pub fn summarize_args_puts_path_first_for_file_tools() {
        let args = serde_json::json!({
            "path": "src/main.rs",
            "old_string": "foo",
            "new_string": "bar"
        });
        let summary = summarize_args(&args);
        assert!(summary.starts_with("path: src/main.rs"));
        assert!(summary.contains("old_string: foo"));
        assert!(summary.contains("new_string: bar"));
    }

    #[test]
    pub fn summarize_args_truncates_long_values() {
        let long_val = "x".repeat(200);
        let args = serde_json::json!({ "content": long_val });
        let summary = summarize_args(&args);
        assert!(summary.contains('…'));
        assert!(summary.len() < 200);
    }

    #[test]
    pub fn summarize_args_unicode_safe_truncation() {
        let long_val = "🦀".repeat(120);
        let args = serde_json::json!({ "content": long_val });
        let summary = summarize_args(&args);
        assert!(summary.contains("content:"));
        assert!(summary.contains('…'));
    }

    #[test]
    pub fn summarize_args_non_object() {
        let args = serde_json::json!("just a string");
        let summary = summarize_args(&args);
        assert!(summary.contains("just a string"));
    }

    #[test]
    fn short_preview_limit_applies_to_non_object_arguments() {
        let profile = RiskProfileConfig {
            approval_preview_chars: 4,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_non_interactive(&profile);
        let args = serde_json::json!([12345]);
        assert_eq!(mgr.preview_args(&args), "[123…");
        assert_eq!(summarize_args(&args), "[12345]");
    }

    #[test]
    fn manager_preview_follows_the_risk_profile_preview_length() {
        let args = serde_json::json!({ "content": "x".repeat(300) });

        let default_mgr = ApprovalManager::for_non_interactive(&RiskProfileConfig::default());
        assert_eq!(
            default_mgr.preview_args(&args),
            format!("content: {}…", "x".repeat(80))
        );

        let widened = RiskProfileConfig {
            approval_preview_chars: 200,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_non_interactive(&widened);
        assert_eq!(
            mgr.preview_args(&args),
            format!("content: {}…", "x".repeat(200))
        );
        assert_eq!(
            mgr.for_new_turn().preview_args(&args),
            mgr.preview_args(&args),
            "a new turn keeps the profile's preview length"
        );
        assert_eq!(
            default_mgr
                .derive_for_risk_profile(&widened)
                .preview_args(&args),
            mgr.preview_args(&args),
            "a derived manager takes the preview length from the new profile"
        );
    }

    #[test]
    fn audit_log_keeps_the_default_summary_length() {
        let mgr = ApprovalManager::for_non_interactive(&RiskProfileConfig {
            approval_preview_chars: 200,
            ..RiskProfileConfig::default()
        });
        let args = serde_json::json!({ "content": "x".repeat(300) });
        mgr.record_decision("file_write", &args, &ApprovalResponse::No, "telegram");
        assert_eq!(mgr.audit_log()[0].arguments_summary, summarize_args(&args));
    }

    // ── non-interactive (channel) mode ────────────────────────

    #[test]
    fn non_interactive_manager_reports_non_interactive() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_config());
        assert!(mgr.is_non_interactive());
    }

    #[test]
    fn interactive_manager_reports_interactive() {
        let mgr = ApprovalManager::from_risk_profile(&supervised_config());
        assert!(!mgr.is_non_interactive());
    }

    #[test]
    fn non_interactive_auto_approve_tools_skip_approval() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_config());
        // auto_approve tools (file_read, memory_recall) should not need approval.
        assert!(!mgr.needs_approval("file_read"));
        assert!(!mgr.needs_approval("memory_recall"));
    }

    #[test]
    fn non_interactive_shell_skips_outer_approval_by_default() {
        let mgr = ApprovalManager::for_non_interactive(&RiskProfileConfig::default());
        assert!(!mgr.needs_approval("shell"));
    }

    #[test]
    fn non_interactive_backchannel_shell_requires_outer_approval() {
        let mgr = ApprovalManager::for_non_interactive_backchannel(&RiskProfileConfig::default());
        assert!(mgr.is_non_interactive());
        assert!(mgr.needs_approval("shell"));
        assert!(mgr.unsupported_backchannel_may_fall_back("shell"));
    }

    #[test]
    fn unsupported_backchannel_fallback_never_bypasses_explicit_always_ask() {
        for always_ask in [vec!["shell".into()], vec!["*".into()]] {
            let risk = RiskProfileConfig {
                always_ask,
                ..RiskProfileConfig::default()
            };
            let mgr = ApprovalManager::for_non_interactive_backchannel(&risk);

            assert!(mgr.needs_approval("shell"));
            assert!(!mgr.unsupported_backchannel_may_fall_back("shell"));
        }
        assert!(
            !ApprovalManager::for_non_interactive_backchannel(&RiskProfileConfig::default())
                .unsupported_backchannel_may_fall_back("file_write")
        );
    }

    #[test]
    fn non_interactive_always_ask_tools_need_approval() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_config());
        // always_ask tools (shell) still report as needing approval,
        // so the tool-call loop will auto-deny them in non-interactive mode.
        assert!(mgr.needs_approval("shell"));
    }

    #[test]
    fn non_interactive_unknown_tools_need_approval_in_supervised() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_config());
        // Unknown tools in supervised mode need approval (will be auto-denied
        // by the tool-call loop for non-interactive managers).
        assert!(mgr.needs_approval("file_write"));
        assert!(mgr.needs_approval("http_request"));
    }

    #[test]
    fn non_interactive_full_autonomy_never_needs_approval() {
        let mgr = ApprovalManager::for_non_interactive(&full_config());
        // Full autonomy with empty always_ask means no approval needed,
        // even in non-interactive mode.
        assert!(!mgr.needs_approval("shell"));
        assert!(!mgr.needs_approval("file_write"));
        assert!(!mgr.needs_approval("anything"));
    }

    fn full_always_ask_config(always_ask: &[&str], auto_approve: &[&str]) -> RiskProfileConfig {
        RiskProfileConfig {
            level: AutonomyLevel::Full,
            always_ask: always_ask.iter().map(|tool| (*tool).to_string()).collect(),
            auto_approve: auto_approve
                .iter()
                .map(|tool| (*tool).to_string())
                .collect(),
            ..RiskProfileConfig::default()
        }
    }

    #[test]
    fn non_interactive_full_autonomy_honors_exact_always_ask() {
        let profile = full_always_ask_config(&[" shell "], &[]);
        for mgr in [
            ApprovalManager::for_non_interactive(&profile),
            ApprovalManager::for_non_interactive_backchannel(&profile),
        ] {
            assert!(
                mgr.needs_approval("shell"),
                "exact always_ask must prompt under Full, including non-interactive"
            );
            assert!(
                !mgr.needs_approval("file_write"),
                "uncovered Full tool must still auto-approve"
            );
        }
    }

    #[test]
    fn non_interactive_full_autonomy_honors_wildcard_always_ask() {
        let profile = full_always_ask_config(&[" * "], &[]);
        for mgr in [
            ApprovalManager::for_non_interactive(&profile),
            ApprovalManager::for_non_interactive_backchannel(&profile),
        ] {
            assert!(mgr.needs_approval("shell"));
            assert!(mgr.needs_approval("file_write"));
            assert!(mgr.needs_approval("anything"));
        }
    }

    #[test]
    fn non_interactive_full_autonomy_always_ask_wins_over_auto_approve() {
        let profile = full_always_ask_config(&["shell"], &["shell"]);
        for mgr in [
            ApprovalManager::for_non_interactive(&profile),
            ApprovalManager::for_non_interactive_backchannel(&profile),
        ] {
            assert!(
                mgr.needs_approval("shell"),
                "always_ask must win over auto_approve under Full non-interactive"
            );
        }
    }

    #[test]
    fn non_interactive_readonly_never_needs_approval() {
        let config = RiskProfileConfig {
            level: AutonomyLevel::ReadOnly,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_non_interactive(&config);
        // ReadOnly blocks execution elsewhere; approval manager does not prompt.
        assert!(!mgr.needs_approval("shell"));
    }

    #[test]
    fn derived_manager_normalizes_always_ask() {
        let parent = ApprovalManager::for_non_interactive(&RiskProfileConfig::default());
        let profile = full_always_ask_config(&[" shell "], &[]);
        let derived = parent.derive_for_risk_profile(&profile);

        assert_eq!(
            derived.approval_requirement("shell"),
            ApprovalRequirement::Prompt
        );
        assert_eq!(derived.always_ask_tools(), vec!["shell"]);
    }

    #[test]
    fn bounded_caller_always_ask_overrides_target_approval() {
        let full = RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        };
        let auto = RiskProfileConfig {
            auto_approve: vec!["file_write".into(), "file_read".into()],
            ..RiskProfileConfig::default()
        };
        for (case, target) in [("full", &full), ("auto_approve", &auto)] {
            let mgr =
                ApprovalManager::for_bounded_non_interactive(target, &[" file_write ".into()]);
            assert_eq!(
                mgr.approval_requirement("file_write"),
                ApprovalRequirement::Prompt,
                "{case}: a caller always_ask entry must not be approved by the target"
            );
            assert_eq!(
                mgr.approval_requirement("file_read"),
                ApprovalRequirement::Approved,
                "{case}: tools the caller did not list keep the target decision"
            );
        }
        let read_only = RiskProfileConfig {
            level: AutonomyLevel::ReadOnly,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_bounded_non_interactive(&read_only, &["file_read".into()]);
        assert_eq!(
            mgr.approval_requirement("file_read"),
            ApprovalRequirement::Prompt,
            "read_only: read tools still run, so the caller entry must apply"
        );
        assert_eq!(
            mgr.approval_requirement("memory_recall"),
            ApprovalRequirement::NotRequired
        );
    }

    #[test]
    fn bounded_caller_always_ask_wildcard_covers_every_tool() {
        let full = RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_bounded_non_interactive(&full, &["*".into()]);
        assert!(mgr.needs_approval("file_read"));
        assert!(mgr.needs_approval("shell"));
    }

    #[test]
    fn bounded_caller_always_ask_overrides_non_interactive_shell_pass_through() {
        let supervised = RiskProfileConfig::default();
        let plain = ApprovalManager::for_bounded_non_interactive(&supervised, &[]);
        assert_eq!(
            plain.approval_requirement("shell"),
            ApprovalRequirement::NotRequired
        );
        let listed = ApprovalManager::for_bounded_non_interactive(&supervised, &["shell".into()]);
        assert_eq!(
            listed.approval_requirement("shell"),
            ApprovalRequirement::Prompt
        );
    }

    #[test]
    fn bounded_caller_always_ask_survives_derive_and_new_turn() {
        let full = RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        };
        let bounded = ApprovalManager::for_bounded_non_interactive(&full, &["file_write".into()]);
        let derived = bounded.derive_for_risk_profile(&RiskProfileConfig {
            auto_approve: vec!["*".into()],
            ..RiskProfileConfig::default()
        });
        for (case, mgr) in [("derived", &derived), ("new_turn", &bounded.for_new_turn())] {
            assert!(mgr.needs_approval("file_write"), "{case}");
            assert_eq!(mgr.always_ask_tools(), vec!["file_write"], "{case}");
        }
    }

    #[test]
    fn caller_always_ask_is_empty_outside_bounded_children() {
        let full = RiskProfileConfig {
            level: AutonomyLevel::Full,
            ..RiskProfileConfig::default()
        };
        assert!(
            ApprovalManager::for_non_interactive(&full)
                .always_ask_tools()
                .is_empty()
        );
        assert!(
            ApprovalManager::from_risk_profile(&full)
                .always_ask_tools()
                .is_empty()
        );
    }

    #[test]
    fn non_interactive_session_allowlist_still_works() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_config());
        assert!(mgr.needs_approval("file_write"));

        // Simulate an "Always" decision (would come from a prior channel run
        // if the tool was auto-approved somehow, e.g. via config change).
        mgr.record_decision(
            "file_write",
            &serde_json::json!({"path": "test.txt"}),
            &ApprovalResponse::Always,
            "telegram",
        );

        assert!(!mgr.needs_approval("file_write"));
    }

    #[test]
    fn non_interactive_always_ask_overrides_session_allowlist() {
        let mgr = ApprovalManager::for_non_interactive(&supervised_config());

        mgr.record_decision(
            "shell",
            &serde_json::json!({"command": "ls"}),
            &ApprovalResponse::Always,
            "telegram",
        );

        // shell is in always_ask, so it still needs approval even after "Always".
        assert!(mgr.needs_approval("shell"));
    }

    // ── ApprovalResponse serde ───────────────────────────────

    #[test]
    fn approval_response_serde_roundtrip() {
        let json = serde_json::to_string(&ApprovalResponse::Always).unwrap();
        assert_eq!(json, "\"always\"");
        let parsed: ApprovalResponse = serde_json::from_str("\"no\"").unwrap();
        assert_eq!(parsed, ApprovalResponse::No);
        let json =
            serde_json::to_string(&ApprovalResponse::ReplaceWith("foo".to_string())).unwrap();
        let parsed: ApprovalResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ApprovalResponse::ReplaceWith("foo".to_string()));
    }

    // ── ApprovalRequest ──────────────────────────────────────

    #[test]
    fn approval_request_serde() {
        let req = ApprovalRequest {
            tool_name: "shell".into(),
            arguments: serde_json::json!({"command": "echo hi"}),
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: ApprovalRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.tool_name, "shell");
    }

    // ──default approved tools in channels ──

    #[test]
    fn non_interactive_allows_default_auto_approve_tools() {
        let config = RiskProfileConfig::default();
        let mgr = ApprovalManager::for_non_interactive(&config);

        for tool in &config.auto_approve {
            assert!(
                !mgr.needs_approval(tool),
                "default auto_approve tool '{tool}' should not need approval in non-interactive mode"
            );
        }
    }

    #[test]
    fn non_interactive_denies_unknown_tools() {
        let config = RiskProfileConfig::default();
        let mgr = ApprovalManager::for_non_interactive(&config);
        assert!(
            mgr.needs_approval("some_unknown_tool"),
            "unknown tool should need approval"
        );
    }

    #[test]
    fn non_interactive_tool_search_is_auto_approved() {
        let config = RiskProfileConfig::default();
        let mgr = ApprovalManager::for_non_interactive(&config);
        assert!(
            !mgr.needs_approval("tool_search"),
            "tool_search discovery must not need approval in non-interactive mode"
        );
    }

    #[test]
    fn non_interactive_weather_is_auto_approved() {
        let config = RiskProfileConfig::default();
        let mgr = ApprovalManager::for_non_interactive(&config);
        assert!(
            !mgr.needs_approval("weather"),
            "weather tool must not need approval — it is in the default auto_approve list"
        );
    }

    #[test]
    fn always_ask_overrides_auto_approve() {
        let config = RiskProfileConfig {
            always_ask: vec!["weather".into()],
            ..RiskProfileConfig::default()
        };
        let mgr = ApprovalManager::for_non_interactive(&config);
        assert!(
            mgr.needs_approval("weather"),
            "always_ask must override auto_approve"
        );
    }

    // ── ChannelApprovalResponse → ApprovalResponse mapping ──────

    #[test]
    fn channel_approve_maps_to_yes() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        let mapped = match ChannelApprovalResponse::Approve {
            ChannelApprovalResponse::Approve => ApprovalResponse::Yes,
            ChannelApprovalResponse::AlwaysApprove => ApprovalResponse::Always,
            ChannelApprovalResponse::Deny => ApprovalResponse::No,
            ChannelApprovalResponse::DenyWithEdit { replacement } => {
                ApprovalResponse::ReplaceWith(replacement)
            }
        };
        assert_eq!(mapped, ApprovalResponse::Yes);
    }

    #[test]
    fn channel_always_approve_maps_to_always() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        let mapped = match ChannelApprovalResponse::AlwaysApprove {
            ChannelApprovalResponse::Approve => ApprovalResponse::Yes,
            ChannelApprovalResponse::AlwaysApprove => ApprovalResponse::Always,
            ChannelApprovalResponse::Deny => ApprovalResponse::No,
            ChannelApprovalResponse::DenyWithEdit { replacement } => {
                ApprovalResponse::ReplaceWith(replacement)
            }
        };
        assert_eq!(mapped, ApprovalResponse::Always);
    }

    #[test]
    fn channel_deny_maps_to_no() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        let mapped = match ChannelApprovalResponse::Deny {
            ChannelApprovalResponse::Approve => ApprovalResponse::Yes,
            ChannelApprovalResponse::AlwaysApprove => ApprovalResponse::Always,
            ChannelApprovalResponse::Deny => ApprovalResponse::No,
            ChannelApprovalResponse::DenyWithEdit { replacement } => {
                ApprovalResponse::ReplaceWith(replacement)
            }
        };
        assert_eq!(mapped, ApprovalResponse::No);
    }

    #[test]
    fn channel_deny_with_edit_maps_to_replace_with() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        let mapped = match (ChannelApprovalResponse::DenyWithEdit {
            replacement: "x".to_string(),
        }) {
            ChannelApprovalResponse::Approve => ApprovalResponse::Yes,
            ChannelApprovalResponse::AlwaysApprove => ApprovalResponse::Always,
            ChannelApprovalResponse::Deny => ApprovalResponse::No,
            ChannelApprovalResponse::DenyWithEdit { replacement } => {
                ApprovalResponse::ReplaceWith(replacement)
            }
        };
        assert!(matches!(mapped, ApprovalResponse::ReplaceWith(s) if s == "x"));
    }

    #[test]
    fn replace_with_is_not_yes_or_no() {
        let r = ApprovalResponse::ReplaceWith("new text".to_string());
        assert_ne!(r, ApprovalResponse::Yes);
        assert_ne!(r, ApprovalResponse::No);
    }

    #[test]
    fn channel_approval_request_serde_roundtrip() {
        use zeroclaw_api::channel::ChannelApprovalRequest;
        let req = ChannelApprovalRequest {
            tool_name: "shell".into(),
            arguments_summary: "command: ls -la".into(),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: ChannelApprovalRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.tool_name, "shell");
        assert_eq!(parsed.arguments_summary, "command: ls -la");
        assert!(!parsed.strict_session_prompt_approval);
    }

    #[test]
    fn strict_session_prompt_approval_marker_is_explicit() {
        use zeroclaw_api::channel::ChannelApprovalRequest;

        let strict = ChannelApprovalRequest {
            tool_name: "session_prompt_set".into(),
            arguments_summary: "id=task".into(),
            // The marker, not this unrelated field's shape, owns the policy.
            raw_arguments: Some(serde_json::json!({"id": "task"})),
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: true,
        };
        let ordinary = ChannelApprovalRequest {
            tool_name: "session_prompt_set".into(),
            arguments_summary: "id=task".into(),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };

        assert!(zeroclaw_api::is_strict_session_prompt_approval(&strict));
        assert!(!zeroclaw_api::is_strict_session_prompt_approval(&ordinary));
    }

    #[test]
    fn channel_approval_response_serde_roundtrip() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        // AlwaysApprove serializes to "always" to match the CLI-side
        // ApprovalResponse::Always and keep audit logs consistent.
        let json = serde_json::to_string(&ChannelApprovalResponse::AlwaysApprove).unwrap();
        assert_eq!(json, "\"always\"");
        let parsed: ChannelApprovalResponse = serde_json::from_str("\"always\"").unwrap();
        assert_eq!(parsed, ChannelApprovalResponse::AlwaysApprove);
        let parsed: ChannelApprovalResponse = serde_json::from_str("\"deny\"").unwrap();
        assert_eq!(parsed, ChannelApprovalResponse::Deny);
    }

    // ── summarize_args secret-key redaction ────────────────────

    #[test]
    fn summarize_args_redacts_known_secret_key_names() {
        let args = serde_json::json!({
            "endpoint": "https://api.example.com",
            "api_key": "sk-very-secret-key-value",
            "oauth_token": "oauth-secret",
            "client_secret": "client-secret",
            "password": "hunter2",
            "private_key": "-----BEGIN PRIVATE KEY-----abc",
            "bearer_token": "bearer-thing",
        });
        let summary = summarize_args(&args);
        for needle in [
            "sk-very-secret-key-value",
            "oauth-secret",
            "client-secret",
            "hunter2",
            "-----BEGIN PRIVATE KEY-----",
            "bearer-thing",
        ] {
            assert!(
                !summary.contains(needle),
                "summary leaked secret value {needle:?}: {summary}"
            );
        }
        assert!(summary.contains("endpoint:"));
        assert!(summary.contains("api.example.com"));
    }

    #[test]
    fn summarize_args_keeps_non_secret_values() {
        let args = serde_json::json!({
            "path": "/tmp/file.txt",
            "limit": 42,
        });
        let summary = summarize_args(&args);
        assert!(summary.contains("/tmp/file.txt"));
        assert!(summary.contains("42"));
    }

    #[test]
    fn summarize_args_redaction_is_case_insensitive_and_substring_aware() {
        let args = serde_json::json!({
            "X-API-Key": "hdrsecret",
            "DBPassword": "dbpw",
            "AuthHeader": "auth-thing",
        });
        let summary = summarize_args(&args);
        for leaked in ["hdrsecret", "dbpw", "auth-thing"] {
            assert!(
                !summary.contains(leaked),
                "redaction missed {leaked:?}: {summary}"
            );
        }
    }
}

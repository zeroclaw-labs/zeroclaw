//! Runtime approval bridge and terminal interaction.
//!
//! Policy and mutable decision state are owned by `zeroclaw-kernel`.
//! This adapter preserves the existing runtime API and owns terminal I/O and
//! Fluent rendering without retaining a second policy or decision state.

#[cfg(unix)]
use std::io::BufReader;
use std::io::{self, BufRead, Write};
use zeroclaw_config::schema::RiskProfileConfig;
pub use zeroclaw_kernel::approval::{
    ApprovalLogEntry, ApprovalRequest, ApprovalRequirement, ApprovalResponse, MAX_REPLACEMENT_LEN,
    looks_like_secret_key, sanitize_tool_replacement, summarize_args,
};

/// Existing runtime entry point for approval policy and terminal prompting.
pub struct ApprovalManager(zeroclaw_kernel::approval::ApprovalManager);

impl std::ops::Deref for ApprovalManager {
    type Target = zeroclaw_kernel::approval::ApprovalManager;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ApprovalManager {
    pub fn from_risk_profile(profile: &RiskProfileConfig) -> Self {
        Self(zeroclaw_kernel::approval::ApprovalManager::from_risk_profile(profile))
    }

    pub fn for_non_interactive(profile: &RiskProfileConfig) -> Self {
        Self(zeroclaw_kernel::approval::ApprovalManager::for_non_interactive(profile))
    }

    pub fn for_non_interactive_backchannel(profile: &RiskProfileConfig) -> Self {
        Self(zeroclaw_kernel::approval::ApprovalManager::for_non_interactive_backchannel(profile))
    }

    pub(crate) fn for_bounded_non_interactive(profile: &RiskProfileConfig) -> Self {
        Self(zeroclaw_kernel::approval::ApprovalManager::for_bounded_non_interactive(profile))
    }

    pub fn derive_for_risk_profile(&self, profile: &RiskProfileConfig) -> Self {
        Self(self.0.derive_for_risk_profile(profile))
    }

    pub fn for_new_turn(&self) -> Self {
        Self(self.0.for_new_turn())
    }

    pub(crate) fn propagates_runtime_command_approval(&self) -> bool {
        self.0.propagates_runtime_command_approval()
    }

    pub(crate) fn unsupported_backchannel_may_fall_back(&self, tool_name: &str) -> bool {
        self.0.unsupported_backchannel_may_fall_back(tool_name)
    }

    /// Prompt the user on the CLI and return their decision.
    /// EOF or a read error means no operator decision was available.
    /// Only called for interactive (CLI) managers. Non-interactive managers
    /// auto-deny in the tool-call loop before reaching this point.
    pub fn prompt_cli(&self, request: &ApprovalRequest) -> io::Result<ApprovalResponse> {
        prompt_cli_interactive(request)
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
        crate::i18n::get_required_cli_string_with_args("cli-approval-request", &tool_args)
    );
    eprintln!("   {summary}");
    eprint!(
        "{}",
        crate::i18n::get_required_cli_string_with_args("cli-approval-prompt", &tool_args)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}

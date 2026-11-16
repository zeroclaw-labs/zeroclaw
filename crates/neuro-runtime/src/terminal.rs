//! Direct terminal commands from messaging channels (`>` prefix).
//!
//! Operators listed in `[peer_groups].operator_peers` may bypass the agent loop
//! and run host shell commands after an interactive confirmation step on the
//! channel surface (Telegram inline keyboard).

use neuro_api::channel::ChannelMessage;
use neuro_api::tool::ToolResult;
use neuro_config::platform::RuntimeAdapter;
use neuro_config::platform::native::NativeRuntime;
use neuro_config::schema::Config;
use std::path::Path;
use std::time::Duration;

const MAX_OUTPUT_BYTES: usize = 1_048_576;
const OPERATOR_COMMAND_TIMEOUT_SECS: u64 = 300;
const TELEGRAM_REPLY_CHAR_LIMIT: usize = 4000;

/// Prefix that marks a message as a direct host terminal command.
pub const DIRECT_TERMINAL_PREFIX: char = '>';

fn normalize_peer_identity(value: &str) -> String {
    value.trim().trim_start_matches('@').to_string()
}

/// Parse `> command` from inbound channel text. Returns the shell command body.
///
/// Telegram reply context is prepended as a blockquote (`> @sender:\n> …`), which
/// must not be mistaken for an operator shell command.
pub fn parse_direct_terminal_command(content: &str) -> Option<String> {
    let trimmed = content.trim();

    // Telegram reply quotes: `> @username:\n> quoted body…`
    if trimmed.starts_with("> @") {
        return None;
    }

    // Voice transcripts (with or without a preceding quote block).
    if trimmed.starts_with("[Voice]") || trimmed.contains("\n\n[Voice]") {
        return None;
    }

    let rest = trimmed.strip_prefix(DIRECT_TERMINAL_PREFIX)?;
    let command = rest.trim();
    if command.is_empty() {
        return None;
    }
    Some(command.to_string())
}

/// Return true when `msg.sender` (or `msg.sender_alt`) is listed in
/// `channel_operator_peers` for this channel.
pub fn is_channel_operator(config: &Config, msg: &ChannelMessage) -> bool {
    let alias = msg.channel_alias.as_deref().unwrap_or("default");
    let operators = config.channel_operator_peers(&msg.channel, alias);
    if operators.is_empty() {
        return false;
    }
    let mut identities = vec![normalize_peer_identity(&msg.sender)];
    if let Some(alt) = &msg.sender_alt {
        identities.push(normalize_peer_identity(alt));
    }
    identities.retain(|id| !id.is_empty());
    if identities.is_empty() {
        return false;
    }
    operators.iter().any(|entry| {
        identities
            .iter()
            .any(|id| normalize_peer_identity(entry) == *id)
    })
}

/// Execute a confirmed operator command on the Neuro host (no agent shell allowlist).
pub async fn execute_operator_command(command: &str, working_dir: &Path) -> ToolResult {
    let runtime = NativeRuntime::new();
    let mut cmd = match runtime.build_shell_command(command, working_dir) {
        Ok(cmd) => cmd,
        Err(e) => {
            return ToolResult {
                success: false,
                output: Default::default(),
                error: Some(format!("Failed to build shell command: {e}")),
            };
        }
    };

    cmd.env_clear();
    for (key, value) in std::env::vars() {
        cmd.env(key, value);
    }
    prepend_current_exe_dir_to_path(&mut cmd);

    #[cfg(unix)]
    cmd.process_group(0);
    cmd.kill_on_drop(true);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.stdin(std::process::Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ToolResult {
                success: false,
                output: Default::default(),
                error: Some(format!("Failed to spawn command: {e}")),
            };
        }
    };

    let stdout_handle = child.stdout.take();
    let stderr_handle = child.stderr.take();

    match tokio::time::timeout(
        Duration::from_secs(OPERATOR_COMMAND_TIMEOUT_SECS),
        child.wait(),
    )
    .await
    {
        Ok(Ok(status)) => {
            let (stdout, stderr) =
                tokio::join!(read_capped(stdout_handle), read_capped(stderr_handle));
            ToolResult {
                success: status.success(),
                output: stdout.into(),
                error: if stderr.is_empty() {
                    None
                } else {
                    Some(stderr)
                },
            }
        }
        Ok(Err(e)) => ToolResult {
            success: false,
            output: Default::default(),
            error: Some(format!("Failed to execute command: {e}")),
        },
        Err(_) => {
            let _ = child.start_kill();
            ToolResult {
                success: false,
                output: Default::default(),
                error: Some(format!(
                    "Command timed out after {OPERATOR_COMMAND_TIMEOUT_SECS}s and was killed"
                )),
            }
        }
    }
}

/// Ensure spawned shells can resolve the running `neuro` binary even when the
/// daemon was started with a minimal PATH (e.g. systemd user units).
fn prepend_current_exe_dir_to_path(cmd: &mut tokio::process::Command) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(bin_dir) = exe.parent() else {
        return;
    };
    let bin_dir = bin_dir.to_string_lossy();
    if bin_dir.is_empty() {
        return;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let new_path = if path.is_empty() {
        std::ffi::OsString::from(bin_dir.as_ref())
    } else {
        let mut combined = std::ffi::OsString::from(bin_dir.as_ref());
        combined.push(":");
        combined.push(path);
        combined
    };
    cmd.env("PATH", new_path);
}

async fn read_capped(reader: Option<impl tokio::io::AsyncRead + Unpin>) -> String {
    use tokio::io::AsyncReadExt;
    let Some(mut reader) = reader else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let remaining = MAX_OUTPUT_BYTES.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n.min(remaining)]);
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Format tool output for a channel reply (plain text).
pub fn format_operator_command_reply(command: &str, result: &ToolResult) -> String {
    let status = if result.success { "✅" } else { "❌" };
    let mut body = format!("{status} `$ {command}`\n\n");
    if !result.output.is_empty() {
        body.push_str(&result.output);
        if !result.output.ends_with('\n') {
            body.push('\n');
        }
    }
    if let Some(err) = &result.error {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(err);
        if !err.ends_with('\n') {
            body.push('\n');
        }
    }
    if body.len() > TELEGRAM_REPLY_CHAR_LIMIT {
        let mut truncated: String = body.chars().take(TELEGRAM_REPLY_CHAR_LIMIT).collect();
        truncated.push_str("\n… [truncated]");
        truncated
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neuro_api::channel::ChannelMessage;

    #[test]
    fn parse_direct_terminal_command_strips_prefix() {
        assert_eq!(
            parse_direct_terminal_command("> ls -la"),
            Some("ls -la".into())
        );
        assert_eq!(
            parse_direct_terminal_command("  > neuro channel list  "),
            Some("neuro channel list".into())
        );
        assert_eq!(parse_direct_terminal_command(">"), None);
        assert_eq!(parse_direct_terminal_command("hello"), None);
    }

    #[test]
    fn parse_direct_terminal_command_ignores_telegram_reply_quotes() {
        let quoted_voice = "> @RadionAiBot:\n> plan text\n\n[Voice] Когда поменять био?";
        assert_eq!(parse_direct_terminal_command(quoted_voice), None);

        let quoted_text = "> @RadionAiBot:\n> \"some post\"\n\nСоздаю комментарий";
        assert_eq!(parse_direct_terminal_command(quoted_text), None);

        assert_eq!(
            parse_direct_terminal_command("[Voice] просто голос без reply"),
            None
        );
    }

    #[test]
    fn is_channel_operator_matches_normalized_identities() {
        use neuro_config::multi_agent::{PeerGroupConfig, PeerUsername};
        use neuro_config::providers::ChannelRef;

        let mut config = Config::default();
        config.peer_groups.insert(
            "telegram_default".into(),
            PeerGroupConfig {
                channel: ChannelRef::new("telegram.default"),
                operator_peers: vec![PeerUsername::new("@alice"), PeerUsername::new("245744282")],
                ..PeerGroupConfig::default()
            },
        );

        let alice = ChannelMessage {
            id: "1".into(),
            sender: "alice".into(),
            reply_target: "1".into(),
            content: "> date".into(),
            channel: "telegram".into(),
            channel_alias: Some("default".into()),
            timestamp: 0,
            thread_ts: None,
            interruption_scope_id: None,
            attachments: Vec::new(),
            subject: None,
            passive_context: false,
            conversation_scope: neuro_api::channel::ChannelConversationScope::Sender,
            explicitly_addressed: false,
            internal_sop_event: None,
            sender_alt: None,
            platform_sender_id: None,
            references: Vec::new(),
            voice_origin: false,
        };
        assert!(is_channel_operator(&config, &alice));

        let bob = ChannelMessage {
            sender: "bob".into(),
            sender_alt: None,
            ..alice.clone()
        };
        assert!(!is_channel_operator(&config, &bob));

        let alice_by_id = ChannelMessage {
            sender: "dimaneuron".into(),
            sender_alt: Some("245744282".into()),
            ..alice.clone()
        };
        assert!(is_channel_operator(&config, &alice_by_id));
    }

    #[tokio::test]
    async fn execute_operator_command_runs_echo() {
        let dir = tempfile::tempdir().unwrap();
        let result = execute_operator_command("echo operator_ok", dir.path()).await;
        assert!(result.success);
        assert!(result.output.contains("operator_ok"));
    }
}

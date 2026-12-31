use async_trait::async_trait;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

/// Unix environment variables shared by coding CLI and MCP stdio subprocesses.
#[cfg(not(target_os = "windows"))]
pub(crate) const SAFE_ENV_VARS: &[&str] = &[
    "PATH", "HOME", "TERM", "LANG", "LC_ALL", "LC_CTYPE", "USER", "SHELL", "TMPDIR",
];

/// Windows process-startup variables plus the profile locations where coding
/// CLIs discover authentication and user configuration.
#[cfg(target_os = "windows")]
#[cfg(any(
    test,
    feature = "tool-claude-code",
    feature = "tool-codex-cli",
    feature = "tool-opencode-cli"
))]
const SAFE_ENV_VARS: &[&str] = &[
    "PATH",
    "PATHEXT",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "TEMP",
    "TMP",
    "TERM",
    "LANG",
    "USERNAME",
];

#[derive(Debug, Clone)]
pub struct CodingCliCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub runtime_env_keys: Vec<OsString>,
    pub working_dir: PathBuf,
    pub timeout_secs: u64,
}

impl CodingCliCommand {
    pub fn new(program: impl Into<OsString>, working_dir: PathBuf, timeout_secs: u64) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            runtime_env_keys: Vec::new(),
            working_dir,
            timeout_secs,
        }
    }

    pub fn arg(&mut self, arg: impl Into<OsString>) -> &mut Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(&mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> &mut Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn runtime_env_key(&mut self, key: impl Into<OsString>) -> &mut Self {
        let key = key.into();
        if !self.runtime_env_keys.contains(&key) {
            self.runtime_env_keys.push(key);
        }
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CodingCliExecutionError {
    #[error("failed to execute command: {0}")]
    Io(#[from] std::io::Error),
    #[error("command timed out")]
    Timeout,
    #[error("failed to prepare command: {0}")]
    Prepare(#[from] anyhow::Error),
}

#[async_trait]
pub trait CodingCliExecutor: Send + Sync {
    async fn output(&self, command: CodingCliCommand) -> Result<Output, CodingCliExecutionError>;
}

#[derive(Debug, Default)]
pub struct DirectCodingCliExecutor;

impl DirectCodingCliExecutor {
    pub fn shared() -> Arc<dyn CodingCliExecutor> {
        Arc::new(Self)
    }
}

#[async_trait]
impl CodingCliExecutor for DirectCodingCliExecutor {
    async fn output(&self, command: CodingCliCommand) -> Result<Output, CodingCliExecutionError> {
        let mut process = Command::new(host_native_program_for_command(&command)?);
        process.args(&command.args);
        process.env_clear();
        for (key, value) in command.env {
            process.env(key, value);
        }
        process.current_dir(command.working_dir);
        capture_coding_cli_output(process, Duration::from_secs(command.timeout_secs)).await
    }
}

/// Run the prepared command with one child owner for output, cancellation and
/// reaping, regardless of whether a runtime/sandbox wrapped the command.
pub async fn capture_coding_cli_output(
    mut process: Command,
    timeout: Duration,
) -> Result<Output, CodingCliExecutionError> {
    use tokio::io::AsyncReadExt as _;

    process
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = crate::managed_child::ManagedChild::spawn(&mut process)?;
    let mut stdout = child
        .take_stdout()
        .ok_or_else(|| std::io::Error::other("missing coding CLI stdout"))?;
    let mut stderr = child
        .take_stderr()
        .ok_or_else(|| std::io::Error::other("missing coding CLI stderr"))?;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let (status, _, _) = tokio::time::timeout(timeout, async {
        tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut stdout_bytes),
            stderr.read_to_end(&mut stderr_bytes),
        )
    })
    .await
    .map_err(|_| CodingCliExecutionError::Timeout)??;
    Ok(Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

pub fn host_native_program(program: &OsStr) -> Result<OsString, CodingCliExecutionError> {
    if cfg!(target_os = "windows") {
        host_native_windows_program(program)
    } else {
        host_native_non_windows_program(program)
    }
}

pub fn host_native_program_for_command(
    command: &CodingCliCommand,
) -> Result<OsString, CodingCliExecutionError> {
    #[cfg(target_os = "windows")]
    {
        host_native_windows_program(&command.program)
    }

    #[cfg(not(target_os = "windows"))]
    {
        match command
            .env
            .iter()
            .rev()
            .find(|(key, _)| key == OsStr::new("PATH"))
        {
            Some((_, path)) => host_native_non_windows_program_with_path(
                &command.program,
                std::env::split_paths(path),
            ),
            None => host_native_non_windows_program(&command.program),
        }
    }
}

fn find_claude_on_path() -> Option<OsString> {
    which::which("claude")
        .ok()
        .map(|path| path.into_os_string())
}

fn host_native_non_windows_program(program: &OsStr) -> Result<OsString, CodingCliExecutionError> {
    zeroclaw_config::platform::resolve_executable(program)
        .map(|path| path.into_os_string())
        .map_err(|error| {
            let detail = error.to_string();
            CodingCliExecutionError::Prepare(anyhow::Error::new(error).context(format!(
                "Unix coding CLI executable {program:?} could not be resolved before applying the workspace working directory: {detail}"
            )))
        })
}

#[cfg(not(target_os = "windows"))]
fn host_native_non_windows_program_with_path<I, P>(
    program: &OsStr,
    path_entries: I,
) -> Result<OsString, CodingCliExecutionError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<std::path::Path>,
{
    zeroclaw_config::platform::resolve_executable_with_path(program, path_entries)
        .map(|path| path.into_os_string())
        .map_err(|error| {
            let detail = error.to_string();
            CodingCliExecutionError::Prepare(anyhow::Error::new(error).context(format!(
                "Unix coding CLI executable {program:?} could not be resolved before applying the workspace working directory: {detail}"
            )))
        })
}

fn host_native_windows_program(program: &OsStr) -> Result<OsString, CodingCliExecutionError> {
    host_native_windows_program_with(program, find_claude_on_path)
}

fn host_native_windows_program_with<F>(
    program: &OsStr,
    find_claude: F,
) -> Result<OsString, CodingCliExecutionError>
where
    F: FnOnce() -> Option<OsString>,
{
    Ok(match program.to_str() {
        Some("codex") => OsString::from("codex.cmd"),
        Some("claude") => find_claude().unwrap_or_else(|| OsString::from("claude.cmd")),
        _ => program.to_os_string(),
    })
}

pub fn add_safe_env(command: &mut CodingCliCommand, safe_vars: &[&str], passthrough: &[String]) {
    for var in safe_vars {
        if let Ok(val) = std::env::var(var) {
            command.env(*var, val);
        }
    }
    for var in passthrough {
        let trimmed = var.trim();
        if !trimmed.is_empty()
            && let Ok(val) = std::env::var(trimmed)
        {
            command.env(trimmed, val);
            command.runtime_env_key(trimmed);
        }
    }
}

/// Add the canonical base environment plus operator-configured passthrough
/// variables to a coding CLI command.
#[cfg(any(
    feature = "tool-claude-code",
    feature = "tool-codex-cli",
    feature = "tool-opencode-cli"
))]
pub(crate) fn add_coding_cli_env(command: &mut CodingCliCommand, passthrough: &[String]) {
    add_safe_env(command, SAFE_ENV_VARS, passthrough);
}

/// Resolve a coding-CLI tool's optional `working_directory` argument to a
/// canonical directory inside `workspace`, or `workspace` itself when absent.
///
/// Both paths must exist: a non-existent path is refused rather than falling
/// back to the raw value, which could bypass the containment check via
/// symlinks or specially crafted path components. `Err` is the refusal the
/// tool returns.
#[cfg(any(
    feature = "tool-claude-code",
    feature = "tool-claude-code-runner",
    feature = "tool-codex-cli",
    feature = "tool-opencode-cli"
))]
pub(crate) fn resolve_working_directory(
    workspace: &std::path::Path,
    args: &serde_json::Value,
) -> Result<PathBuf, zeroclaw_api::tool::ToolResult> {
    use zeroclaw_api::tool::ToolResult;

    let Some(wd) = args.get("working_directory").and_then(|v| v.as_str()) else {
        return Ok(workspace.to_path_buf());
    };
    let wd_path = PathBuf::from(wd);
    let wd_path = if wd_path.is_relative() {
        workspace.join(&wd_path)
    } else {
        wd_path
    };
    let canonical_wd = wd_path.canonicalize().map_err(|_| {
        ToolResult::err(format!(
            "working_directory '{wd}' does not exist or is not accessible"
        ))
    })?;
    let canonical_ws = workspace.canonicalize().map_err(|_| {
        ToolResult::err(format!(
            "workspace directory '{}' does not exist or is not accessible",
            workspace.display()
        ))
    })?;
    if !canonical_wd.starts_with(&canonical_ws) {
        return Err(ToolResult::err(format!(
            "working_directory '{wd}' is outside the workspace '{}'",
            workspace.display()
        )));
    }
    Ok(canonical_wd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_executor_preserves_argument_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let arguments = [
            "",
            "two words",
            "--option-looking-prompt",
            "问题🦀 e\u{301}",
            "line one\nline two",
            "\"quoted\" 'single' \\ path",
            "$(printf expanded); * $HOME",
            "",
        ];
        let mut command = CodingCliCommand::new("/bin/sh", dir.path().to_path_buf(), 10);
        // The fixed probe prints each positional argument with a NUL delimiter;
        // argument contents are never interpolated into the shell program.
        command.args(["-c", "printf '%s\\0' \"$@\"", "argv-probe"]);
        command.args(arguments);

        let output = DirectCodingCliExecutor.output(command).await.unwrap();
        assert!(
            output.status.success(),
            "argument probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut expected = Vec::new();
        for argument in arguments {
            expected.extend_from_slice(argument.as_bytes());
            expected.push(0);
        }
        assert_eq!(output.stdout, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_executor_reaps_leader_even_with_descendant_holding_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = CodingCliCommand::new("/bin/sh", dir.path().to_path_buf(), 5);
        command.args(["-c", "printf out; printf err >&2; /bin/sleep 60 & exit 7"]);
        let output = DirectCodingCliExecutor.output(command).await.unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
    }

    #[test]
    fn host_native_windows_program_preserves_known_cli_shims() {
        assert_eq!(
            host_native_windows_program_with(OsStr::new("codex"), || None).unwrap(),
            OsString::from("codex.cmd")
        );
        assert_eq!(
            host_native_windows_program_with(OsStr::new("claude"), || None).unwrap(),
            OsString::from("claude.cmd")
        );
        assert_eq!(
            host_native_windows_program_with(OsStr::new("claude"), || Some(OsString::from(
                r"C:\Tools\claude.exe"
            )))
            .unwrap(),
            OsString::from(r"C:\Tools\claude.exe")
        );
        assert_eq!(
            host_native_windows_program_with(OsStr::new("opencode"), || None).unwrap(),
            OsString::from("opencode")
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn host_native_program_leaves_names_neutral_on_non_windows() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("codex");
        // Resolve an existing executable instead of writing a fresh one.
        std::os::unix::fs::symlink("/bin/sh", &program).unwrap();
        assert_eq!(
            host_native_non_windows_program_with_path(OsStr::new("codex"), [dir.path()]).unwrap(),
            program.canonicalize().unwrap().into_os_string()
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn host_native_non_windows_program_resolves_every_program_before_workspace_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        // Resolve an existing executable instead of writing a fresh one.
        std::os::unix::fs::symlink("/bin/sh", &program).unwrap();
        assert_eq!(
            host_native_non_windows_program_with_path(OsStr::new("claude"), [dir.path()]).unwrap(),
            program.canonicalize().unwrap().into_os_string()
        );
        let error = host_native_non_windows_program_with_path(
            OsStr::new("missing-coding-cli"),
            [dir.path()],
        )
        .expect_err("unresolved Unix Claude path should fail closed");
        assert!(
            error.to_string().contains("was not found on PATH"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn command_specific_path_is_authoritative_for_launcher_resolution() {
        let first = tempfile::tempdir().unwrap();
        let selected = tempfile::tempdir().unwrap();
        let program = selected.path().join("codex");
        // Resolve an existing executable instead of writing a fresh one.
        std::os::unix::fs::symlink("/bin/sh", &program).unwrap();

        let mut command = CodingCliCommand::new("codex", PathBuf::from("."), 5);
        command.env("PATH", first.path().as_os_str());
        command.env("PATH", selected.path().as_os_str());

        assert_eq!(
            host_native_program_for_command(&command).unwrap(),
            program.canonicalize().unwrap().into_os_string()
        );
    }

    #[test]
    fn runtime_env_keys_are_explicit_and_deduplicated() {
        let mut command = CodingCliCommand::new("codex", PathBuf::from("."), 5);

        command.env("PATH", "/usr/bin");
        command.runtime_env_key("OPENAI_API_KEY");
        command.runtime_env_key("OPENAI_API_KEY");

        assert_eq!(
            command.env,
            vec![(OsString::from("PATH"), OsString::from("/usr/bin"))]
        );
        assert_eq!(
            command.runtime_env_keys,
            vec![OsString::from("OPENAI_API_KEY")]
        );
    }

    #[cfg(any(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn direct_executor_runs_windows_child_with_only_allowlisted_environment() {
        let comspec = std::env::var_os("COMSPEC").expect("Windows should define COMSPEC");
        let mut command = CodingCliCommand::new(comspec, std::env::temp_dir(), 10);
        command.args(["/d", "/c", "set"]);
        add_coding_cli_env(&mut command, &[]);

        let expected_keys = command
            .env
            .iter()
            .map(|(key, _)| key.to_string_lossy().to_ascii_uppercase())
            .collect::<std::collections::HashSet<_>>();
        for required_key in ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "SYSTEMROOT"] {
            assert!(
                expected_keys.contains(required_key),
                "Windows test process should define {required_key}"
            );
        }

        let blocked_keys = [
            "PROCESSOR_ARCHITECTURE",
            "COMPUTERNAME",
            "OS",
            "NUMBER_OF_PROCESSORS",
        ]
        .into_iter()
        .filter(|key| std::env::var_os(key).is_some())
        .collect::<Vec<_>>();
        assert!(
            !blocked_keys.is_empty(),
            "Windows test process should define a non-allowlisted variable"
        );

        let output = DirectCodingCliExecutor
            .output(command)
            .await
            .expect("allowlisted environment should launch cmd.exe");
        assert!(
            output.status.success(),
            "cmd.exe environment probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // cmd.exe synthesizes variables such as PROMPT, so assert the inherited
        // boundary instead of requiring exact equality with the command input.
        let child_keys = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                line.split_once('=')
                    .map(|(key, _)| key.to_ascii_uppercase())
            })
            .collect::<std::collections::HashSet<_>>();

        for expected_key in expected_keys {
            assert!(
                child_keys.contains(&expected_key),
                "allowlisted {expected_key} did not reach the Windows child"
            );
        }
        for blocked_key in blocked_keys {
            assert!(
                !child_keys.contains(blocked_key),
                "non-allowlisted {blocked_key} leaked through env_clear()"
            );
        }
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn safe_env_vars_match_the_unix_allowlist() {
        assert_eq!(
            SAFE_ENV_VARS,
            &[
                "PATH", "HOME", "TERM", "LANG", "LC_ALL", "LC_CTYPE", "USER", "SHELL", "TMPDIR",
            ],
            "coding CLI subprocess inheritance must remain an explicit security allowlist"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn safe_env_vars_match_the_windows_allowlist() {
        assert_eq!(
            SAFE_ENV_VARS,
            &[
                "PATH",
                "PATHEXT",
                "HOME",
                "USERPROFILE",
                "HOMEDRIVE",
                "HOMEPATH",
                "APPDATA",
                "LOCALAPPDATA",
                "SYSTEMROOT",
                "SYSTEMDRIVE",
                "WINDIR",
                "COMSPEC",
                "TEMP",
                "TMP",
                "TERM",
                "LANG",
                "USERNAME",
            ],
            "coding CLI subprocess inheritance must remain an explicit security allowlist"
        );
    }

    /// The adapter tests need all three coding-CLI tools compiled in.
    #[cfg(all(
        feature = "tool-claude-code",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    mod adapters {
        use super::*;
        use crate::claude_code::ClaudeCodeTool;
        use crate::codex_cli::CodexCliTool;
        use crate::opencode_cli::OpenCodeCliTool;
        use std::sync::Mutex;
        use zeroclaw_api::tool::Tool;
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::policy::SecurityPolicy;
        use zeroclaw_config::schema::{ClaudeCodeConfig, CodexCliConfig, OpenCodeCliConfig};

        #[derive(Default)]
        struct RecordingExecutor {
            commands: Mutex<Vec<CodingCliCommand>>,
        }

        #[async_trait]
        impl CodingCliExecutor for RecordingExecutor {
            async fn output(
                &self,
                command: CodingCliCommand,
            ) -> Result<Output, CodingCliExecutionError> {
                self.commands
                    .lock()
                    .expect("recorded command lock should not be poisoned")
                    .push(command);
                Err(CodingCliExecutionError::Timeout)
            }
        }

        #[cfg(any(unix, windows))]
        struct UnicodeOutputExecutor;

        #[cfg(any(unix, windows))]
        #[async_trait]
        impl CodingCliExecutor for UnicodeOutputExecutor {
            async fn output(
                &self,
                _command: CodingCliCommand,
            ) -> Result<Output, CodingCliExecutionError> {
                #[cfg(unix)]
                use std::os::unix::process::ExitStatusExt;
                #[cfg(windows)]
                use std::os::windows::process::ExitStatusExt;

                Ok(Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: "a🦀éZ".as_bytes().to_vec(),
                    stderr: b"diagnostic".to_vec(),
                })
            }
        }

        #[cfg(any(unix, windows))]
        #[tokio::test]
        async fn every_adapter_caps_unicode_stdout_at_a_complete_codepoint() {
            let workspace = tempfile::tempdir().unwrap();
            let security = Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Full,
                workspace_dir: workspace.path().to_path_buf(),
                ..SecurityPolicy::default()
            });
            let executor = Arc::new(UnicodeOutputExecutor);
            for (cap, expected) in [
                (0, "\n... [output truncated]"),
                (4, "a\n... [output truncated]"),
                (5, "a🦀\n... [output truncated]"),
                (8, "a🦀éZ"),
            ] {
                let tools: Vec<Box<dyn Tool>> = vec![
                    Box::new(ClaudeCodeTool::new_with_executor(
                        security.clone(),
                        ClaudeCodeConfig {
                            max_output_bytes: cap,
                            ..ClaudeCodeConfig::default()
                        },
                        executor.clone(),
                    )),
                    Box::new(CodexCliTool::new_with_executor(
                        security.clone(),
                        CodexCliConfig {
                            max_output_bytes: cap,
                            ..CodexCliConfig::default()
                        },
                        executor.clone(),
                    )),
                    Box::new(OpenCodeCliTool::new_with_executor(
                        security.clone(),
                        OpenCodeCliConfig {
                            max_output_bytes: cap,
                            ..OpenCodeCliConfig::default()
                        },
                        executor.clone(),
                    )),
                ];
                for tool in tools {
                    let result = tool
                        .execute(serde_json::json!({"prompt": "output probe"}))
                        .await
                        .unwrap();
                    assert!(result.success, "{} at cap {cap}", tool.name());
                    assert_eq!(
                        result.output.as_str(),
                        expected,
                        "{} at cap {cap}",
                        tool.name()
                    );
                    assert_eq!(result.error.as_deref(), Some("diagnostic"));
                }
            }
        }

        #[tokio::test]
        async fn every_adapter_applies_the_canonical_environment_boundary() {
            let workspace = tempfile::tempdir().expect("temporary workspace");
            let security = Arc::new(SecurityPolicy {
                autonomy: AutonomyLevel::Full,
                workspace_dir: workspace.path().to_path_buf(),
                ..SecurityPolicy::default()
            });
            let recorder = Arc::new(RecordingExecutor::default());
            let passthrough_key = if cfg!(target_os = "windows") {
                "PROCESSOR_ARCHITECTURE"
            } else {
                "PWD"
            };
            assert!(
                std::env::var_os(passthrough_key).is_some(),
                "test process should define {passthrough_key}"
            );
            let passthrough = vec![passthrough_key.to_string()];
            let tools: Vec<Box<dyn Tool>> = vec![
                Box::new(ClaudeCodeTool::new_with_executor(
                    security.clone(),
                    ClaudeCodeConfig {
                        env_passthrough: passthrough.clone(),
                        ..ClaudeCodeConfig::default()
                    },
                    recorder.clone(),
                )),
                Box::new(CodexCliTool::new_with_executor(
                    security.clone(),
                    CodexCliConfig {
                        env_passthrough: passthrough.clone(),
                        ..CodexCliConfig::default()
                    },
                    recorder.clone(),
                )),
                Box::new(OpenCodeCliTool::new_with_executor(
                    security,
                    OpenCodeCliConfig {
                        env_passthrough: passthrough,
                        ..OpenCodeCliConfig::default()
                    },
                    recorder.clone(),
                )),
            ];
            for tool in tools {
                tool.execute(serde_json::json!({"prompt": "environment probe"}))
                    .await
                    .unwrap_or_else(|error| panic!("{} adapter failed: {error}", tool.name()));
            }

            let commands = std::mem::take(
                &mut *recorder
                    .commands
                    .lock()
                    .expect("recorded command lock should not be poisoned"),
            );
            assert_eq!(
                commands
                    .iter()
                    .map(|command| command.program.clone())
                    .collect::<Vec<_>>(),
                ["claude", "codex", "opencode"].map(OsString::from).to_vec()
            );

            // Compare names only so assertion failures cannot expose host paths.
            let mut expected_env_keys = SAFE_ENV_VARS
                .iter()
                .filter(|key| std::env::var_os(**key).is_some())
                .map(|key| OsString::from(*key))
                .collect::<std::collections::BTreeSet<_>>();
            expected_env_keys.insert(OsString::from(passthrough_key));

            for command in commands {
                assert_eq!(
                    command
                        .env
                        .iter()
                        .map(|(key, _)| key.clone())
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected_env_keys,
                    "{} must use the canonical coding CLI environment",
                    command.program.to_string_lossy()
                );
                assert_eq!(
                    command.runtime_env_keys,
                    vec![OsString::from(passthrough_key)],
                    "{} must keep configured passthrough explicit at runtime boundaries",
                    command.program.to_string_lossy()
                );
            }
        }
    }

    /// Every coding-CLI tool confines `working_directory` to the workspace the
    /// same way: the same refusals with the same text, and the same directory
    /// handed to the CLI when the path is accepted. No CLI is ever started: the
    /// three direct adapters get an executor that only records the directory,
    /// and the runner gets an invalid `slack_channel`, which it refuses before
    /// starting tmux.
    #[cfg(any(
        feature = "tool-claude-code",
        feature = "tool-claude-code-runner",
        feature = "tool-codex-cli",
        feature = "tool-opencode-cli"
    ))]
    #[tokio::test]
    async fn coding_cli_tools_confine_working_directory_to_workspace() {
        use zeroclaw_api::tool::{Tool, ToolOutput};
        use zeroclaw_config::autonomy::AutonomyLevel;
        use zeroclaw_config::policy::SecurityPolicy;

        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<PathBuf>>);

        #[async_trait]
        impl CodingCliExecutor for Recorder {
            async fn output(
                &self,
                command: CodingCliCommand,
            ) -> Result<Output, CodingCliExecutionError> {
                self.0.lock().unwrap().push(command.working_dir);
                Err(CodingCliExecutionError::Timeout)
            }
        }

        type Build = fn(Arc<SecurityPolicy>, Arc<Recorder>) -> Box<dyn Tool>;
        let tools: &[Build] = &[
            #[cfg(feature = "tool-claude-code")]
            |security, recorder| {
                Box::new(crate::claude_code::ClaudeCodeTool::new_with_executor(
                    security,
                    Default::default(),
                    recorder,
                ))
            },
            #[cfg(feature = "tool-claude-code-runner")]
            |security, _| {
                Box::new(crate::claude_code_runner::ClaudeCodeRunnerTool::new(
                    security,
                    Default::default(),
                    "http://localhost:3000".into(),
                ))
            },
            #[cfg(feature = "tool-codex-cli")]
            |security, recorder| {
                Box::new(crate::codex_cli::CodexCliTool::new_with_executor(
                    security,
                    Default::default(),
                    recorder,
                ))
            },
            #[cfg(feature = "tool-opencode-cli")]
            |security, recorder| {
                Box::new(crate::opencode_cli::OpenCodeCliTool::new_with_executor(
                    security,
                    Default::default(),
                    recorder,
                ))
            },
        ];

        let workspace = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let ws = workspace.path().to_path_buf();
        std::fs::create_dir(ws.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), ws.join("link")).unwrap();
        let gone = ws.join("gone");
        // An existing directory outside the workspace, spelled losslessly.
        #[cfg(unix)]
        let out = "/";
        #[cfg(not(unix))]
        let out = outside.path().to_str().expect("UTF-8 temp path");
        // Spellings that differ from their canonical form, so the directory the
        // CLI gets shows whether it was canonicalized.
        let ws_dotted = ws.join("sub").join("..");
        let sub_dotted = "sub/../sub";
        let missing = "working_directory 'missing' does not exist or is not accessible";
        let outside_ws = |wd: &str| {
            format!(
                "working_directory '{wd}' is outside the workspace '{}'",
                ws.display()
            )
        };
        // (workspace_dir, working_directory, Ok(directory the CLI gets) or Err(refusal))
        let cases = [
            (ws_dotted.clone(), None, Ok(ws_dotted.clone())),
            (
                ws.clone(),
                Some(sub_dotted),
                Ok(ws.join("sub").canonicalize().unwrap()),
            ),
            (ws.clone(), Some("missing"), Err(missing.to_string())),
            (ws.clone(), Some(out), Err(outside_ws(out))),
            (
                gone.clone(),
                Some(out),
                Err(format!(
                    "workspace directory '{}' does not exist or is not accessible",
                    gone.display()
                )),
            ),
            (gone.clone(), Some("missing"), Err(missing.to_string())),
            #[cfg(unix)]
            (ws.clone(), Some("link"), Err(outside_ws("link"))),
        ];

        for build in tools {
            for (workspace_dir, working_directory, expected) in &cases {
                let recorder = Arc::new(Recorder::default());
                let tool = build(
                    Arc::new(SecurityPolicy {
                        autonomy: AutonomyLevel::Full,
                        workspace_dir: workspace_dir.clone(),
                        ..SecurityPolicy::default()
                    }),
                    Arc::clone(&recorder),
                );
                let mut args = serde_json::json!({
                    "prompt": "hello",
                    "slack_channel": "not-a-channel",
                });
                if let Some(wd) = working_directory {
                    args["working_directory"] = serde_json::json!(wd);
                }
                let result = tool.execute(args).await.unwrap();
                let name = tool.name();
                let started = recorder.0.lock().unwrap().clone();
                match expected {
                    Err(refusal) => {
                        assert!(!result.success, "{name}: {working_directory:?}");
                        assert_eq!(result.error.as_deref(), Some(refusal.as_str()), "{name}");
                        assert_eq!(result.output, ToolOutput::default(), "{name}");
                        assert!(started.is_empty(), "{name}: {working_directory:?}");
                    }
                    Ok(_) if name == "claude_code_runner" => {
                        let error = result.error.as_deref().unwrap_or_default();
                        assert!(error.starts_with("slack_channel must be"), "{error}");
                    }
                    // Claude Code strips a Windows verbatim prefix before dispatch.
                    Ok(dir) if name == "claude_code" => {
                        let dir = crate::util_helpers::clean_verbatim_path(dir);
                        assert_eq!(started, [dir], "{name}: {working_directory:?}");
                    }
                    Ok(dir) => {
                        assert_eq!(
                            started,
                            std::slice::from_ref(dir),
                            "{name}: {working_directory:?}"
                        );
                    }
                }
            }
        }
    }
}

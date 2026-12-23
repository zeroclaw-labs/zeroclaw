use crate::schema::DockerRuntimeConfig;
use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use zeroclaw_api::runtime_traits::{RuntimeAdapter, ShellCommandCleanup, ShellDialect};

/// Canonicalization failures that the runtime layer can present through
/// localized tool diagnostics without parsing an English error chain.
#[derive(Debug, thiserror::Error)]
pub enum DockerWorkspaceMountError {
    #[error("Failed to canonicalize Docker workspace path {path}")]
    WorkspacePath {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("Failed to canonicalize Docker workspace root {path}")]
    AllowedRoot {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Docker runtime with lightweight container isolation.
#[derive(Debug, Clone)]
pub struct DockerRuntime {
    config: DockerRuntimeConfig,
    /// Absolute launcher resolved by the TUI-aware runtime factory, when one
    /// was supplied. Ambient callers continue resolving at command build time.
    resolved_launcher: Option<PathBuf>,
}

impl DockerRuntime {
    pub fn new(config: DockerRuntimeConfig) -> Self {
        Self {
            config,
            resolved_launcher: None,
        }
    }

    pub(crate) fn with_resolved_launcher(
        config: DockerRuntimeConfig,
        resolved_launcher: Option<PathBuf>,
    ) -> Self {
        Self {
            config,
            resolved_launcher,
        }
    }

    fn workspace_mount_path(&self, workspace_dir: &Path) -> Result<PathBuf> {
        let resolved = workspace_dir.canonicalize().map_err(|source| {
            DockerWorkspaceMountError::WorkspacePath {
                path: workspace_dir.display().to_string(),
                source,
            }
        })?;

        if !resolved.is_absolute() {
            anyhow::bail!(
                "Docker runtime requires an absolute workspace path, got: {}",
                resolved.display()
            );
        }

        if resolved == Path::new("/") {
            anyhow::bail!("Refusing to mount filesystem root (/) into docker runtime");
        }

        if self.config.allowed_workspace_roots.is_empty() {
            return Ok(resolved);
        }

        let allowed_roots = self
            .config
            .allowed_workspace_roots
            .iter()
            .map(|root| {
                Path::new(root).canonicalize().map_err(|source| {
                    DockerWorkspaceMountError::AllowedRoot {
                        path: root.clone(),
                        source,
                    }
                })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let allowed = allowed_roots.iter().any(|root| resolved.starts_with(root));

        if !allowed {
            anyhow::bail!(
                "Workspace path {} is not in runtime.docker.allowed_workspace_roots",
                resolved.display()
            );
        }

        Ok(resolved)
    }

    fn validated_workspace_mount(&self, workspace_dir: &Path) -> Result<Option<PathBuf>> {
        if !self.config.mount_workspace {
            return Ok(None);
        }

        self.workspace_mount_path(workspace_dir)
            .with_context(|| {
                format!(
                    "Failed to validate workspace mount path {}",
                    workspace_dir.display()
                )
            })
            .map(Some)
    }

    fn build_shell_command_inner(
        &self,
        command: &str,
        workspace_dir: &Path,
        env_keys: &[&OsStr],
    ) -> anyhow::Result<tokio::process::Command> {
        let host_workspace = self.validated_workspace_mount(workspace_dir)?;

        #[cfg(unix)]
        let docker = if let Some(resolved_launcher) = &self.resolved_launcher {
            resolved_launcher.clone()
        } else {
            crate::platform::resolve_executable(OsStr::new("docker")).map_err(|error| {
                anyhow::Error::new(error).context(
                    "Docker runtime launcher could not be resolved before command construction",
                )
            })?
        };
        #[cfg(not(unix))]
        let docker = PathBuf::from("docker");

        self.build_shell_command_with_launcher(
            command,
            host_workspace.as_deref(),
            env_keys,
            &docker,
        )
    }

    fn build_shell_command_with_launcher(
        &self,
        command: &str,
        host_workspace: Option<&Path>,
        env_keys: &[&OsStr],
        docker: &Path,
    ) -> anyhow::Result<tokio::process::Command> {
        let mut process = tokio::process::Command::new(docker);
        process
            .arg("run")
            .arg("--name")
            .arg(format!(
                "{DOCKER_SHELL_CONTAINER_PREFIX}{}",
                uuid::Uuid::new_v4()
            ))
            .arg("--rm")
            .arg("--init")
            .arg("--interactive");

        let network = self.config.network.trim();
        if !network.is_empty() {
            process.arg("--network").arg(network);
        }

        if let Some(memory_limit_mb) = self.config.memory_limit_mb.filter(|mb| *mb > 0) {
            process.arg("--memory").arg(format!("{memory_limit_mb}m"));
        }

        if let Some(cpu_limit) = self.config.cpu_limit.filter(|cpus| *cpus > 0.0) {
            process.arg("--cpus").arg(cpu_limit.to_string());
        }

        if self.config.read_only_rootfs {
            process.arg("--read-only");
        }

        for key in env_keys {
            let key = docker_env_key(key)?;
            process.arg("--env").arg(key);
        }

        if let Some(host_workspace) = host_workspace {
            process
                .arg("--volume")
                .arg(format!("{}:/workspace:rw", host_workspace.display()))
                .arg("--workdir")
                .arg("/workspace");
        }

        process
            .arg(self.config.image.trim())
            .arg("sh")
            .arg("-c")
            .arg(command);

        Ok(process)
    }

    #[cfg(test)]
    fn build_shell_command_for_test(
        &self,
        command: &str,
        workspace_dir: &Path,
    ) -> anyhow::Result<tokio::process::Command> {
        let host_workspace = self.validated_workspace_mount(workspace_dir)?;
        self.build_shell_command_with_launcher(
            command,
            host_workspace.as_deref(),
            &[],
            Path::new("docker"),
        )
    }

    #[cfg(test)]
    fn build_shell_command_with_env_keys_for_test(
        &self,
        command: &str,
        workspace_dir: &Path,
        env_keys: &[&OsStr],
    ) -> anyhow::Result<tokio::process::Command> {
        let host_workspace = self.validated_workspace_mount(workspace_dir)?;
        self.build_shell_command_with_launcher(
            command,
            host_workspace.as_deref(),
            env_keys,
            Path::new("docker"),
        )
    }
}

fn docker_env_key(key: &OsStr) -> Result<&str> {
    let key = key
        .to_str()
        .context("Docker runtime environment passthrough key must be valid UTF-8")?;
    if key.is_empty() || key.contains('=') {
        anyhow::bail!("Docker runtime environment passthrough key must be a variable name");
    }
    Ok(key)
}

const DOCKER_SHELL_CONTAINER_PREFIX: &str = "zeroclaw-shell-";

fn is_runtime_owned_container_name(name: &str) -> bool {
    name.strip_prefix(DOCKER_SHELL_CONTAINER_PREFIX)
        .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok())
}

/// Outcome of probing/removing a runtime-owned Docker container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalOutcome {
    Confirmed,
    Absent,
    Unconfirmed,
}

fn classify_removal_output(output: &std::process::Output, target: &str) -> RemovalOutcome {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout_trimmed = stdout.trim();
    let stderr_trimmed = stderr.trim();

    // Docker versions differ: forced absence may exit nonzero or zero with a
    // target-scoped diagnostic, or exit zero silently. Neither proves removal
    // while the run request can still create the container.
    let target_not_found = format!("No such container: {target}");
    if stdout_trimmed.is_empty()
        && (stderr_trimmed.contains(&target_not_found)
            || (output.status.success() && stderr_trimmed.is_empty()))
    {
        return RemovalOutcome::Absent;
    }

    if output.status.success() && stdout_trimmed == target && stderr_trimmed.is_empty() {
        return RemovalOutcome::Confirmed;
    }

    RemovalOutcome::Unconfirmed
}

fn format_unconfirmed_removal_detail(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parts: Vec<&str> = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        format!("exit status {}", output.status)
    } else {
        parts.join("; ")
    }
}

fn sync_launch_context(removal: &mut tokio::process::Command, process: &tokio::process::Command) {
    // Use the same Docker context/host and credentials as the launcher,
    // without inheriting additional variables from the daemon process.
    removal.env_clear();
    for (key, value) in process.as_std().get_envs() {
        if let Some(value) = value {
            removal.env(key, value);
        }
    }
    if let Some(directory) = process.as_std().get_current_dir() {
        removal.current_dir(directory);
    }
}

/// A per-invocation removal operation derived from the built `docker run`.
struct DockerShellCleanup {
    target: String,
    removal: tokio::process::Command,
}

#[async_trait::async_trait]
impl ShellCommandCleanup for DockerShellCleanup {
    async fn cleanup(
        &mut self,
        child: &mut tokio::process::Child,
        process: &tokio::process::Command,
    ) -> Result<()> {
        sync_launch_context(&mut self.removal, process);

        loop {
            // Only an absence observed AFTER launcher exit is conclusive:
            // it could create a container and exit while `rm` is in flight.
            let launcher_finished = child.try_wait()?.is_some();
            let output = self
                .removal
                .output()
                .await
                .context("Docker container cleanup failed")?;
            match classify_removal_output(&output, &self.target) {
                RemovalOutcome::Confirmed => return Ok(()),
                RemovalOutcome::Absent if launcher_finished => {
                    // --rm already removed it, or the launcher failed before
                    // creation. A running launcher may still be pulling/creating;
                    // keep it alive and retry rather than losing that race.
                    return Ok(());
                }
                RemovalOutcome::Absent => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                RemovalOutcome::Unconfirmed => {
                    anyhow::bail!(
                        "Docker container cleanup failed: unconfirmed removal response: {}",
                        format_unconfirmed_removal_detail(&output)
                    );
                }
            }
        }
    }
}

impl RuntimeAdapter for DockerRuntime {
    fn shell_command_cleanup(
        &self,
        command: &tokio::process::Command,
    ) -> Result<Option<Box<dyn ShellCommandCleanup>>> {
        let mut args = command.as_std().get_args();
        anyhow::ensure!(
            args.next() == Some(OsStr::new("run")) && args.next() == Some(OsStr::new("--name")),
            "Docker shell cleanup requires the runtime-built command"
        );
        let name = args
            .next()
            .context("Docker shell command is missing its container name")?;
        let target = name
            .to_str()
            .filter(|value| is_runtime_owned_container_name(value))
            .context("Docker cleanup target is not a valid runtime-owned name")?
            .to_owned();
        let mut removal = tokio::process::Command::new(command.as_std().get_program());
        removal
            .args([
                OsStr::new("rm"),
                OsStr::new("--force"),
                OsStr::new("--"),
                name,
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        Ok(Some(Box::new(DockerShellCleanup { target, removal })))
    }

    fn name(&self) -> &str {
        "docker"
    }

    fn has_filesystem_access(&self) -> bool {
        self.config.mount_workspace
    }

    fn storage_path(&self) -> PathBuf {
        if self.config.mount_workspace {
            PathBuf::from("/workspace/.zeroclaw")
        } else {
            PathBuf::from("/tmp/.zeroclaw")
        }
    }

    fn isolates_commands(&self) -> bool {
        true
    }

    fn supports_long_running(&self) -> bool {
        false
    }

    fn memory_budget(&self) -> u64 {
        self.config
            .memory_limit_mb
            .map_or(0, |mb| mb.saturating_mul(1024 * 1024))
    }

    fn shell_dialect(&self) -> ShellDialect {
        ShellDialect::Posix
    }

    fn build_shell_command(
        &self,
        command: &str,
        workspace_dir: &Path,
    ) -> anyhow::Result<tokio::process::Command> {
        self.build_shell_command_inner(command, workspace_dir, &[])
    }

    fn build_shell_command_with_env_keys(
        &self,
        command: &str,
        workspace_dir: &Path,
        env_keys: &[&OsStr],
    ) -> anyhow::Result<tokio::process::Command> {
        self.build_shell_command_inner(command, workspace_dir, env_keys)
    }

    fn build_shell_command_with_effective_path(
        &self,
        command: &str,
        workspace_dir: &Path,
        effective_path: Option<&OsStr>,
    ) -> anyhow::Result<tokio::process::Command> {
        #[cfg(unix)]
        if let Some(path) = effective_path {
            let host_workspace = self.validated_workspace_mount(workspace_dir)?;
            let resolved_launcher = crate::platform::resolve_executable_with_path(
                OsStr::new("docker"),
                std::env::split_paths(path),
            )
            .map_err(|error| {
                anyhow::Error::new(error).context(
                    "Docker runtime launcher could not be resolved in the effective child PATH",
                )
            })?;
            return self.build_shell_command_with_launcher(
                command,
                host_workspace.as_deref(),
                &[],
                &resolved_launcher,
            );
        }

        #[cfg(not(unix))]
        let _ = effective_path;

        self.build_shell_command(command, workspace_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_runtime_name() {
        let runtime = DockerRuntime::new(DockerRuntimeConfig::default());
        assert_eq!(runtime.name(), "docker");
    }

    #[test]
    fn docker_runtime_memory_budget() {
        let cfg = DockerRuntimeConfig {
            memory_limit_mb: Some(256),
            ..Default::default()
        };
        let runtime = DockerRuntime::new(cfg);
        assert_eq!(runtime.memory_budget(), 256 * 1024 * 1024);
    }

    #[test]
    fn docker_reports_posix_shell_dialect() {
        let runtime = DockerRuntime::new(DockerRuntimeConfig::default());
        assert_eq!(runtime.shell_dialect(), ShellDialect::Posix);
    }

    #[test]
    fn docker_shell_invocations_have_distinct_runtime_owned_names() {
        let runtime = DockerRuntime::new(DockerRuntimeConfig::default());
        let build = || {
            runtime
                .build_shell_command_with_launcher(
                    "echo --name another-container",
                    None,
                    &[],
                    Path::new("docker"),
                )
                .unwrap()
        };
        let first = build();
        let second = build();
        let name = |command: &tokio::process::Command| {
            let args = command.as_std().get_args().collect::<Vec<_>>();
            assert_eq!(args[0], "run");
            assert_eq!(args[1], "--name");
            assert_eq!(args[3], "--rm");
            let name = args[2].to_str().unwrap();
            assert!(name.starts_with("zeroclaw-shell-"));
            assert_ne!(name, "another-container");
            name.to_owned()
        };
        assert_ne!(name(&first), name(&second));
    }

    #[test]
    fn docker_cleanup_refuses_commands_without_a_runtime_owned_name() {
        let runtime = DockerRuntime::new(DockerRuntimeConfig::default());
        for args in [
            vec![],
            vec!["start", "--name", "other"],
            vec!["run"],
            vec!["run", "--name"],
            vec!["run", "--name", ""],
            vec!["run", "--name", "other-container"],
            vec!["run", "--name", "zeroclaw-shell-not-a-uuid"],
            vec!["run", "--name", "--force"],
            vec!["run", "--rm", "alpine", "sh", "-c", "echo --name other"],
        ] {
            let mut command = tokio::process::Command::new("docker");
            command.args(&args);
            assert!(runtime.shell_command_cleanup(&command).is_err(), "{args:?}");
        }

        let built = runtime
            .build_shell_command_with_launcher("echo ok", None, &[], Path::new("docker"))
            .unwrap();
        assert!(runtime.shell_command_cleanup(&built).unwrap().is_some());
    }

    #[test]
    fn classify_removal_output_distinguishes_confirmed_absent_and_unconfirmed() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        let status = |code: i32| {
            #[cfg(unix)]
            {
                std::process::ExitStatus::from_raw(code << 8)
            }
            #[cfg(windows)]
            {
                std::process::ExitStatus::from_raw(code as u32)
            }
        };
        let output = |code: i32, stdout: &str, stderr: &str| std::process::Output {
            status: status(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };

        let target = "zeroclaw-shell-abc";
        assert_eq!(
            classify_removal_output(&output(0, "zeroclaw-shell-abc\n", ""), target),
            RemovalOutcome::Confirmed
        );
        assert_eq!(
            classify_removal_output(
                &output(
                    1,
                    "",
                    "Error response from daemon: No such container: zeroclaw-shell-abc\n"
                ),
                target
            ),
            RemovalOutcome::Absent
        );
        assert_eq!(
            classify_removal_output(
                &output(
                    0,
                    "",
                    "Error response from daemon: No such container: zeroclaw-shell-abc\n"
                ),
                target
            ),
            RemovalOutcome::Absent
        );
        assert_eq!(
            classify_removal_output(&output(0, "", ""), target),
            RemovalOutcome::Absent
        );
        assert_eq!(
            classify_removal_output(
                &output(
                    1,
                    "",
                    "Error response from daemon: No such container: other-container\n"
                ),
                target
            ),
            RemovalOutcome::Unconfirmed
        );
        assert_eq!(
            classify_removal_output(
                &output(
                    0,
                    "unexpected\n",
                    "Error response from daemon: No such container: zeroclaw-shell-abc\n"
                ),
                target
            ),
            RemovalOutcome::Unconfirmed
        );
        assert_eq!(
            classify_removal_output(&output(0, "other-container\n", ""), target),
            RemovalOutcome::Unconfirmed
        );
        assert_eq!(
            classify_removal_output(&output(0, "zeroclaw-shell-abc\n", "warning"), target),
            RemovalOutcome::Unconfirmed
        );
        assert_eq!(
            classify_removal_output(&output(1, "", "daemon unavailable"), target),
            RemovalOutcome::Unconfirmed
        );
        assert_eq!(
            format_unconfirmed_removal_detail(&output(1, "", "daemon unavailable\n")),
            "daemon unavailable"
        );
        assert_eq!(
            format_unconfirmed_removal_detail(&output(1, "out\n", "err\n")),
            "out; err"
        );
        assert!(
            format_unconfirmed_removal_detail(&output(1, "", "")).starts_with("exit status "),
            "empty non-zero output should report exit status"
        );
    }

    #[test]
    fn docker_build_shell_command_includes_runtime_flags() {
        let cfg = DockerRuntimeConfig {
            image: "alpine:3.20".into(),
            network: "none".into(),
            memory_limit_mb: Some(128),
            cpu_limit: Some(1.5),
            read_only_rootfs: true,
            mount_workspace: true,
            allowed_workspace_roots: Vec::new(),
        };
        let runtime = DockerRuntime::new(cfg);

        let workspace = std::env::temp_dir();
        let command = runtime
            .build_shell_command_for_test("echo hello", &workspace)
            .unwrap();
        let debug = format!("{command:?}");

        assert!(debug.contains("docker"));
        assert!(debug.contains("--memory"));
        assert!(debug.contains("128m"));
        assert!(debug.contains("--cpus"));
        assert!(debug.contains("1.5"));
        assert!(debug.contains("--workdir"));
        assert!(debug.contains("echo hello"));
    }

    #[test]
    fn docker_build_shell_command_forwards_env_keys_without_values() {
        let cfg = DockerRuntimeConfig {
            image: "alpine:3.20".into(),
            mount_workspace: false,
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);
        let secret_value = "secret-value-should-not-appear-in-docker-args";

        let command = runtime
            .build_shell_command_with_env_keys_for_test(
                "printf '%s' \"$ZC_CLI_TOKEN\"",
                &std::env::temp_dir(),
                &[
                    std::ffi::OsStr::new("ZC_CLI_TOKEN"),
                    std::ffi::OsStr::new("OPENAI_API_KEY"),
                ],
            )
            .unwrap();
        let debug = format!("{command:?}");

        assert!(debug.contains("--env"));
        assert!(debug.contains("ZC_CLI_TOKEN"));
        assert!(debug.contains("OPENAI_API_KEY"));
        assert!(!debug.contains("ZC_CLI_TOKEN="));
        assert!(!debug.contains("OPENAI_API_KEY="));
        assert!(!debug.contains(secret_value));
    }

    #[test]
    fn docker_build_shell_command_rejects_env_key_values() {
        let runtime = DockerRuntime::new(DockerRuntimeConfig {
            mount_workspace: false,
            ..DockerRuntimeConfig::default()
        });

        let result = runtime.build_shell_command_with_env_keys_for_test(
            "echo hello",
            &std::env::temp_dir(),
            &[std::ffi::OsStr::new("ZC_CLI_TOKEN=secret")],
        );

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("variable name"));
    }

    #[test]
    fn docker_workspace_allowlist_blocks_outside_paths() {
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cfg = DockerRuntimeConfig {
            allowed_workspace_roots: vec![allowed.path().to_string_lossy().into_owned()],
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);

        let err = runtime
            .build_shell_command_for_test("echo test", outside.path())
            .unwrap_err();
        let message = format!("{err:#}");

        assert!(
            message.contains("is not in runtime.docker.allowed_workspace_roots"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn docker_workspace_allowlist_rejects_missing_traversal_path() {
        let allowed = tempfile::tempdir().unwrap();
        let workspace = allowed
            .path()
            .join("missing")
            .join("..")
            .join("..")
            .join("escape");
        let cfg = DockerRuntimeConfig {
            allowed_workspace_roots: vec![allowed.path().to_string_lossy().into_owned()],
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);

        let err = runtime
            .build_shell_command_for_test("echo test", &workspace)
            .unwrap_err();
        let message = format!("{err:#}");

        assert!(
            message.contains("Failed to canonicalize Docker workspace path"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn docker_workspace_allowlist_rejects_missing_configured_root() {
        let allowed = tempfile::tempdir().unwrap();
        let workspace = allowed.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let missing_root = allowed.path().join("missing-root");
        let cfg = DockerRuntimeConfig {
            allowed_workspace_roots: vec![
                allowed.path().to_string_lossy().into_owned(),
                missing_root.to_string_lossy().into_owned(),
            ],
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);

        let err = runtime
            .build_shell_command_for_test("echo test", &workspace)
            .unwrap_err();
        let message = format!("{err:#}");

        assert!(
            message.contains("Failed to canonicalize Docker workspace root"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn docker_workspace_allowlist_accepts_existing_path_under_root() {
        let allowed = tempfile::tempdir().unwrap();
        let workspace = allowed.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let cfg = DockerRuntimeConfig {
            allowed_workspace_roots: vec![allowed.path().to_string_lossy().into_owned()],
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);

        let command = runtime
            .build_shell_command_for_test("echo test", &workspace)
            .unwrap();
        let canonical_workspace = workspace.canonicalize().unwrap();
        let expected_mount = format!("{}:/workspace:rw", canonical_workspace.display());

        assert!(
            command
                .as_std()
                .get_args()
                .any(|arg| arg == std::ffi::OsStr::new(&expected_mount))
        );
    }

    // ── §3.3 / §3.4 Docker mount & network isolation tests ──

    #[test]
    fn docker_build_shell_command_includes_network_flag() {
        let cfg = DockerRuntimeConfig {
            network: "none".into(),
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);
        let workspace = std::env::temp_dir();
        let cmd = runtime
            .build_shell_command_for_test("echo hello", &workspace)
            .unwrap();
        let debug = format!("{cmd:?}");
        assert!(
            debug.contains("--network") && debug.contains("none"),
            "must include --network none for isolation"
        );
    }

    #[test]
    fn docker_build_shell_command_includes_read_only_flag() {
        let cfg = DockerRuntimeConfig {
            read_only_rootfs: true,
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);
        let workspace = std::env::temp_dir();
        let cmd = runtime
            .build_shell_command_for_test("echo hello", &workspace)
            .unwrap();
        let debug = format!("{cmd:?}");
        assert!(
            debug.contains("--read-only"),
            "must include --read-only flag when read_only_rootfs is set"
        );
    }

    #[cfg(unix)]
    #[test]
    fn docker_refuses_root_mount() {
        let cfg = DockerRuntimeConfig {
            mount_workspace: true,
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);
        let result = runtime.build_shell_command_for_test("echo test", Path::new("/"));
        assert!(
            result.is_err(),
            "mounting filesystem root (/) must be refused"
        );
        let error_chain = format!("{:#}", result.unwrap_err());
        assert!(
            error_chain.contains("root"),
            "expected root-mount error chain, got: {error_chain}"
        );
    }

    #[test]
    fn docker_no_memory_flag_when_not_configured() {
        let cfg = DockerRuntimeConfig {
            memory_limit_mb: None,
            ..DockerRuntimeConfig::default()
        };
        let runtime = DockerRuntime::new(cfg);
        let workspace = std::env::temp_dir();
        let cmd = runtime
            .build_shell_command_for_test("echo hello", &workspace)
            .unwrap();
        let debug = format!("{cmd:?}");
        assert!(
            !debug.contains("--memory"),
            "should not include --memory when not configured"
        );
    }

    #[cfg(unix)]
    #[test]
    fn docker_effective_path_uses_injected_absolute_entry() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("docker");
        std::fs::write(&launcher, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = DockerRuntime::new(DockerRuntimeConfig {
            mount_workspace: false,
            ..DockerRuntimeConfig::default()
        });

        let path = std::env::join_paths([
            PathBuf::new(),
            PathBuf::from("relative-decoy"),
            dir.path().to_path_buf(),
        ])
        .unwrap();
        let command = runtime
            .build_shell_command_with_effective_path(
                "echo hello",
                dir.path(),
                Some(path.as_os_str()),
            )
            .unwrap();
        assert_eq!(
            command.as_std().get_program(),
            launcher.canonicalize().unwrap().as_os_str()
        );
    }

    #[cfg(unix)]
    #[test]
    fn docker_effective_path_rejects_empty_and_relative_only_values() {
        let runtime = DockerRuntime::new(DockerRuntimeConfig::default());
        for path in [
            std::ffi::OsString::new(),
            std::ffi::OsString::from("relative-only"),
        ] {
            let error = runtime
                .build_shell_command_with_effective_path(
                    "echo hello",
                    &std::env::temp_dir(),
                    Some(path.as_os_str()),
                )
                .unwrap_err();
            assert!(format!("{error:#}").contains("not found on PATH"));
        }
    }
}

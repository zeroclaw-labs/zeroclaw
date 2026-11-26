//! Sandbox trait for pluggable OS-level isolation.

use async_trait::async_trait;
use std::ffi::OsStr;
use std::process::Command;

#[async_trait]
pub trait Sandbox: Send + Sync {
    fn wrap_command(&self, cmd: &mut Command) -> std::io::Result<()>;

    /// Opt in only when this backend preserves literal argument boundaries.
    fn wrap_literal_command(&self, _cmd: &mut Command) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "sandbox does not support direct executable arguments",
        ))
    }

    /// Wrap a runtime-built shell command with its pre-resolution identity.
    ///
    /// Host sandboxes retain the resolved program in `cmd`. A container
    /// sandbox may instead use `shell_program` inside its image, without
    /// changing how its own host launcher is resolved. `None` means that the
    /// runtime does not expose a direct shell program.
    fn wrap_shell_command(
        &self,
        cmd: &mut Command,
        _shell_program: Option<&OsStr>,
    ) -> std::io::Result<()> {
        self.wrap_command(cmd)
    }

    /// Report a retained construction failure without probing backend availability.
    fn check_initialization(&self) -> std::io::Result<()> {
        Ok(())
    }

    /// Whether a separately spawned cleanup helper retains the launch authority.
    /// Replacing or confining backends must fail closed unless they mediate both.
    fn allows_unwrapped_runtime_cleanup(&self) -> bool {
        false
    }

    fn is_available(&self) -> bool;

    /// Return the human-readable name of this sandbox backend.
    /// Used in logs and diagnostics to identify which isolation strategy is
    /// active (e.g., `"firejail"`, `"bubblewrap"`, `"none"`).
    fn name(&self) -> &str;

    /// Return a brief description of the isolation guarantees this sandbox provides.
    /// Displayed in status output and health checks so operators can verify
    /// the active security posture.
    fn description(&self) -> &str;

    /// Return a reason when this sandbox cannot preserve coding CLI semantics.
    ///
    /// Coding CLI tools need a writable validated working directory and selected
    /// environment values to reach the actual CLI process. Container-style or
    /// replacing wrappers that cannot preserve those semantics must fail closed
    /// instead of spawning a misleading partial sandbox.
    fn coding_cli_unsupported_reason(&self) -> Option<&'static str> {
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct NoopSandbox;

impl Sandbox for NoopSandbox {
    fn allows_unwrapped_runtime_cleanup(&self) -> bool {
        true
    }

    fn wrap_literal_command(&self, cmd: &mut Command) -> std::io::Result<()> {
        self.wrap_command(cmd)
    }

    fn wrap_command(&self, _cmd: &mut Command) -> std::io::Result<()> {
        // Pass through unchanged
        Ok(())
    }

    fn is_available(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "none"
    }

    fn description(&self) -> &str {
        "No sandboxing (application-layer security only)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_sandbox_name() {
        assert_eq!(NoopSandbox.name(), "none");
    }

    #[test]
    fn noop_sandbox_is_always_available() {
        assert!(NoopSandbox.is_available());
        assert!(NoopSandbox.check_initialization().is_ok());
    }

    #[test]
    fn noop_sandbox_wrap_command_is_noop() {
        let mut cmd = Command::new("echo");
        cmd.arg("test");
        let original_program = cmd.get_program().to_string_lossy().to_string();
        let original_args: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().to_string())
            .collect();

        let sandbox = NoopSandbox;
        assert!(sandbox.wrap_command(&mut cmd).is_ok());

        // Command should be unchanged
        assert_eq!(cmd.get_program().to_string_lossy(), original_program);
        assert_eq!(
            cmd.get_args()
                .map(|s| s.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            original_args
        );
    }
}

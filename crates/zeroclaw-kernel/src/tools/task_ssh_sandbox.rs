//! Keep host task SSH and OS-sandboxed executors in separate runtimes.
use crate::security::Sandbox;
use std::{ffi::OsStr, process::Command, sync::Arc};

pub(super) fn host_broker_configured() -> bool {
    std::env::var_os("ZEROCLAW_SSH_TASK_HELPER").is_some()
}

pub(super) struct TaskSshSandbox {
    sandbox: Arc<dyn Sandbox>,
    broker_configured: fn() -> bool,
}

impl TaskSshSandbox {
    pub(super) fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        if host_broker_configured() && sandbox.name() != "none" {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(serde_json::json!({"sandbox": sandbox.name()})),
                crate::i18n::get_required_cli_string("tool-shell-ssh-broker-sandbox-unsupported")
            );
        }
        Self {
            sandbox,
            broker_configured: host_broker_configured,
        }
    }

    fn check_task(&self) -> std::io::Result<()> {
        // The daemon's helper opt-in applies across every turn, including work
        // without the broker owner's task-local state. Deny before wrapping,
        // even before a broker starts, rather than race an active-owner count.
        if self.sandbox.name() != "none"
            && ((self.broker_configured)() || zeroclaw_tools::task_ssh::current().is_some())
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                crate::i18n::get_required_cli_string("tool-shell-ssh-broker-sandbox-unsupported"),
            ));
        }
        Ok(())
    }
}

impl Sandbox for TaskSshSandbox {
    fn wrap_command(&self, command: &mut Command) -> std::io::Result<()> {
        self.check_task()?;
        self.sandbox.wrap_command(command)
    }
    fn wrap_literal_command(&self, command: &mut Command) -> std::io::Result<()> {
        self.check_task()?;
        self.sandbox.wrap_literal_command(command)
    }
    fn wrap_shell_command(
        &self,
        command: &mut Command,
        shell: Option<&OsStr>,
    ) -> std::io::Result<()> {
        self.check_task()?;
        self.sandbox.wrap_shell_command(command, shell)
    }
    fn check_initialization(&self) -> std::io::Result<()> {
        self.sandbox.check_initialization()
    }
    fn allows_unwrapped_runtime_cleanup(&self) -> bool {
        // Retain both this wrapper's host-broker admission and the wrapped
        // backend's own authority for independently spawned cleanup.
        self.check_task().is_ok() && self.sandbox.allows_unwrapped_runtime_cleanup()
    }
    fn is_available(&self) -> bool {
        self.sandbox.is_available()
    }
    fn name(&self) -> &str {
        self.sandbox.name()
    }
    fn description(&self) -> &str {
        self.sandbox.description()
    }
    fn coding_cli_unsupported_reason(&self) -> Option<&'static str> {
        self.sandbox.coding_cli_unsupported_reason()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Witness {
        wraps: Arc<AtomicUsize>,
        backend: &'static str,
        allows_cleanup: bool,
    }
    impl Sandbox for Witness {
        fn wrap_command(&self, _: &mut Command) -> std::io::Result<()> {
            self.wraps.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn allows_unwrapped_runtime_cleanup(&self) -> bool {
            self.allows_cleanup
        }
        fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &str {
            self.backend
        }
        fn description(&self) -> &str {
            "synthetic sandbox"
        }
    }
    #[tokio::test]
    async fn runtime_cleanup_requires_both_wrapped_authority_and_host_broker_admission() {
        let noop = TaskSshSandbox {
            sandbox: Arc::new(crate::security::NoopSandbox),
            broker_configured: || true,
        };
        assert!(noop.allows_unwrapped_runtime_cleanup());

        let misleading_none = TaskSshSandbox {
            sandbox: Arc::new(Witness {
                wraps: Arc::new(AtomicUsize::new(0)),
                backend: "none",
                allows_cleanup: false,
            }),
            broker_configured: || false,
        };
        assert!(!misleading_none.allows_unwrapped_runtime_cleanup());

        let affirmative = Arc::new(Witness {
            wraps: Arc::new(AtomicUsize::new(0)),
            backend: "firejail",
            allows_cleanup: true,
        });
        let configured = TaskSshSandbox {
            sandbox: affirmative.clone(),
            broker_configured: || true,
        };
        assert!(!configured.allows_unwrapped_runtime_cleanup());

        let idle = TaskSshSandbox {
            sandbox: affirmative,
            broker_configured: || false,
        };
        assert!(idle.allows_unwrapped_runtime_cleanup());
        zeroclaw_tools::task_ssh::scope_inherited(
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "synthetic-task".into(),
                state_dir: "synthetic-state".into(),
            }),
            async {
                assert!(!idle.allows_unwrapped_runtime_cleanup());
            },
        )
        .await;
        assert!(idle.allows_unwrapped_runtime_cleanup());
    }

    #[tokio::test]
    async fn ssh_task_blocks_all_sandboxed_subprocess_wrappers_before_launch() {
        let wraps = Arc::new(AtomicUsize::new(0));
        let sandbox = TaskSshSandbox {
            sandbox: Arc::new(Witness {
                wraps: wraps.clone(),
                backend: "firejail",
                allows_cleanup: false,
            }),
            broker_configured: || false,
        };
        let mut command = Command::new("synthetic-not-executed");
        sandbox.wrap_command(&mut command).unwrap();
        // Witness accepts ordinary commands but does not opt in to literal argv.
        assert_eq!(
            sandbox
                .wrap_literal_command(&mut command)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
        zeroclaw_tools::task_ssh::scope_inherited(
            Some(zeroclaw_tools::task_ssh::SshTask {
                id: "synthetic-task".into(),
                state_dir: "synthetic-state".into(),
            }),
            async {
                assert_eq!(
                    sandbox.wrap_command(&mut command).unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                assert_eq!(
                    sandbox
                        .wrap_literal_command(&mut command)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                assert_eq!(
                    sandbox
                        .wrap_shell_command(&mut command, None)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                assert_eq!(wraps.load(Ordering::SeqCst), 1);
                let unsandboxed = TaskSshSandbox {
                    sandbox: Arc::new(Witness {
                        wraps: wraps.clone(),
                        backend: "none",
                        allows_cleanup: false,
                    }),
                    broker_configured: || true,
                };
                unsandboxed.wrap_command(&mut command).unwrap();
            },
        )
        .await;
        sandbox.wrap_command(&mut command).unwrap();
        assert_eq!(wraps.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn configured_host_broker_blocks_foreign_turns_before_any_executor_wrap() {
        let wraps = Arc::new(AtomicUsize::new(0));
        let sandbox = Arc::new(TaskSshSandbox {
            sandbox: Arc::new(Witness {
                wraps: wraps.clone(),
                backend: "firejail",
                allows_cleanup: false,
            }),
            broker_configured: || true,
        });
        // No broker, network or environment mutation is needed. Fresh Tokio
        // tasks deliberately lack the owning turn's task-local identity.
        for executor in ["shell", "coding-cli", "git"] {
            let sandbox = sandbox.clone();
            ::zeroclaw_spawn::spawn!(async move {
                assert!(zeroclaw_tools::task_ssh::current().is_none());
                let mut command = Command::new(executor);
                assert_eq!(
                    sandbox.wrap_command(&mut command).unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                assert_eq!(
                    sandbox
                        .wrap_literal_command(&mut command)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                assert_eq!(
                    sandbox
                        .wrap_shell_command(&mut command, None)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::PermissionDenied
                );
            })
            .await
            .unwrap();
        }
        assert_eq!(wraps.load(Ordering::SeqCst), 0);
    }
}

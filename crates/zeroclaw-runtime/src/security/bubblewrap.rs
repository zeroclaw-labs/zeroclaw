//! Bubblewrap sandbox (user namespaces for Linux/macOS)

use crate::security::traits::Sandbox;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use zeroclaw_config::platform::resolve_executable;

const CAPABILITY_DROPS: &[&str] = &["CAP_SYS_ADMIN", "CAP_SYS_PTRACE"];

#[derive(Debug, Clone, Copy, Default)]
struct BubblewrapHardeningSupport {
    cap_drop: bool,
}

/// Bubblewrap sandbox backend
#[derive(Debug, Clone, Copy, Default)]
pub struct BubblewrapSandbox;

impl BubblewrapSandbox {
    pub fn new() -> std::io::Result<Self> {
        let sandbox = Self;
        sandbox.version_launcher()?;
        Ok(sandbox)
    }

    pub fn probe() -> std::io::Result<Self> {
        Self::new()
    }

    fn resolve_launcher() -> std::io::Result<PathBuf> {
        resolve_executable(OsStr::new("bwrap")).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Bubblewrap launcher could not be resolved: {error}"),
            )
        })
    }

    fn version_launcher(&self) -> std::io::Result<PathBuf> {
        let launcher = Self::resolve_launcher()?;
        let output = Command::new(&launcher)
            .arg("--version")
            .output()
            .map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!(
                        "Bubblewrap launcher at {} could not be probed: {error}",
                        launcher.display()
                    ),
                )
            })?;
        if !output.status.success() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "Bubblewrap launcher at {} is unavailable",
                    launcher.display()
                ),
            ));
        }

        Ok(launcher)
    }

    fn detect_hardening_support(launcher: &std::path::Path) -> BubblewrapHardeningSupport {
        let support = Command::new(launcher)
            .arg("--help")
            .env_clear()
            .output()
            .map(|output| {
                Self::support_from_help(
                    &String::from_utf8_lossy(&output.stdout),
                    &String::from_utf8_lossy(&output.stderr),
                )
            })
            .unwrap_or_default();

        Self::log_incomplete_hardening_support(support);
        support
    }

    #[cfg(test)]
    fn for_test() -> Self {
        Self
    }

    fn support_from_help(stdout: &str, stderr: &str) -> BubblewrapHardeningSupport {
        let contains = |flag| stdout.contains(flag) || stderr.contains(flag);

        BubblewrapHardeningSupport {
            cap_drop: contains("--cap-drop"),
        }
    }

    fn log_incomplete_hardening_support(support: BubblewrapHardeningSupport) {
        if support.cap_drop {
            return;
        }

        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "backend": "bubblewrap",
                    "cap_drop": support.cap_drop,
                })),
            "bubblewrap sandbox hardening support is incomplete"
        );
    }

    fn append_capability_drops(cmd: &mut Command, support: BubblewrapHardeningSupport) {
        if !support.cap_drop {
            return;
        }

        for capability in CAPABILITY_DROPS {
            cmd.args(["--cap-drop", capability]);
        }
    }

    #[cfg(test)]
    fn wrap_command_with_support(
        &self,
        cmd: &mut Command,
        support: BubblewrapHardeningSupport,
    ) -> std::io::Result<()> {
        self.wrap_command_with_launcher(cmd, support, Path::new("bwrap"))
    }

    fn wrap_command_with_launcher(
        &self,
        cmd: &mut Command,
        support: BubblewrapHardeningSupport,
        launcher: &Path,
    ) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, None)?;
        Self::wrap_invocation(cmd, support, launcher, &invocation);
        Ok(())
    }

    fn wrap_invocation(
        cmd: &mut Command,
        support: BubblewrapHardeningSupport,
        launcher: &Path,
        invocation: &[OsString],
    ) {
        let mut bwrap_cmd = Self::isolated_command(launcher, support);
        bwrap_cmd.args(invocation);
        *cmd = bwrap_cmd;
    }

    fn isolated_command(launcher: &Path, support: BubblewrapHardeningSupport) -> Command {
        let mut bwrap_cmd = Command::new(launcher);
        bwrap_cmd.args([
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/usr/local",
            "/usr/local",
            "--ro-bind",
            "/bin",
            "/bin",
            "--ro-bind",
            "/sbin",
            "/sbin",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--bind",
            "/tmp",
            "/tmp",
            "--unshare-all",
            "--die-with-parent",
        ]);
        Self::append_capability_drops(&mut bwrap_cmd, support);
        for lib_dir in &["/lib64", "/lib"] {
            if std::path::Path::new(lib_dir).exists() {
                bwrap_cmd.args(["--ro-bind", lib_dir, lib_dir]);
            }
        }
        bwrap_cmd
    }
}

impl Sandbox for BubblewrapSandbox {
    fn wrap_literal_command(&self, cmd: &mut Command) -> std::io::Result<()> {
        let program = Path::new(cmd.get_program());
        let workspace = cmd
            .get_current_dir()
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        if !program.is_absolute() || !workspace.is_absolute() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let launcher = Self::resolve_launcher()?;
        let mut wrapped =
            Self::isolated_command(&launcher, Self::detect_hardening_support(&launcher));
        // Select the cwd *inside* the existing namespace. If it isn't visible,
        // bwrap refuses rather than mounting new host paths or substituting `/`.
        wrapped
            .arg("--chdir")
            .arg(workspace)
            .arg("--")
            .arg(program)
            .args(cmd.get_args());
        *cmd = wrapped;
        Ok(())
    }

    fn wrap_shell_command(
        &self,
        cmd: &mut Command,
        shell_program: Option<&OsStr>,
    ) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, shell_program)?;
        let launcher = Self::resolve_launcher()?;
        let support = Self::detect_hardening_support(&launcher);
        Self::wrap_invocation(cmd, support, &launcher, &invocation);
        Ok(())
    }

    fn wrap_command(&self, cmd: &mut Command) -> std::io::Result<()> {
        let launcher = Self::resolve_launcher()?;
        let support = Self::detect_hardening_support(&launcher);
        self.wrap_command_with_launcher(cmd, support, &launcher)
    }

    fn is_available(&self) -> bool {
        self.version_launcher().is_ok()
    }

    fn name(&self) -> &str {
        "bubblewrap"
    }

    fn description(&self) -> &str {
        "User namespace sandbox (requires bwrap)"
    }

    fn coding_cli_unsupported_reason(&self) -> Option<&'static str> {
        Some(
            "bubblewrap sandbox does not bind the validated workspace or select the validated working directory inside the namespace",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bubblewrap_shell_identity_survives_replacing_wrapper() {
        let mut cmd = Command::new("/usr/bin/busybox");
        cmd.args(["-c", "printf '%s' \"$0\""]);
        let invocation =
            crate::security::shell_identity::invocation_with(&cmd, Some(OsStr::new("sh")), || {
                Ok(PathBuf::from("/usr/bin/env"))
            })
            .unwrap();
        BubblewrapSandbox::wrap_invocation(
            &mut cmd,
            BubblewrapHardeningSupport::default(),
            Path::new("/usr/bin/bwrap"),
            &invocation,
        );
        assert_eq!(cmd.get_program(), "/usr/bin/bwrap");
        assert!(
            cmd.get_args().collect::<Vec<_>>().ends_with(
                &invocation
                    .iter()
                    .map(OsString::as_os_str)
                    .collect::<Vec<_>>()
            )
        );
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|s| s.to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn literal_command_requires_resolved_program_and_explicit_workspace() {
        for (program, cwd) in [
            ("echo", Some("/tmp")),
            ("/bin/echo", None),
            ("/bin/echo", Some(".")),
        ] {
            let mut cmd = Command::new(program);
            if let Some(cwd) = cwd {
                cmd.current_dir(cwd);
            }
            assert_eq!(
                BubblewrapSandbox
                    .wrap_literal_command(&mut cmd)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires bwrap and usable user namespaces"]
    async fn literal_skill_under_bubblewrap_requires_its_grant_and_preserves_argument_and_cwd() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        let dir = workspace.path();
        let recorder = dir.join("recorder");
        std::fs::write(
            &recorder,
            "#!/bin/sh\nprintf '%s' \"$#\" > called\nprintf '%s' \"$1\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o700)).unwrap();
        let skill = dir.join("skills/sample");
        std::fs::create_dir_all(&skill).unwrap();
        let manifest = format!(
            "[skill]\nname='sample'\ndescription='test'\n\
             [[tools]]\nname='record'\ndescription='record text'\nkind='shell'\n\
             argv=['{}','{{{{text}}}}']\n[tools.args]\ntext='message'\n",
            recorder.display()
        );
        std::fs::write(skill.join("SKILL.toml"), manifest).unwrap();
        let (skills, dropped) =
            crate::skills::load_skills_from_directory(&dir.join("skills"), false);
        assert!(dropped.is_empty());
        let sandbox = Arc::new(BubblewrapSandbox::new().unwrap());
        let text = "--literal '雪' \"quoted\"\n{{text}}  ";
        let marker = dir.join("called");
        for granted_tool in ["sibling__record", "sample__record"] {
            let policy = crate::security::SecurityPolicy {
                workspace_dir: dir.to_owned(),
                sandbox_enabled: Some(true),
                allowed_commands: vec![],
                skill_executable_grants: [(granted_tool.into(), recorder.clone())].into(),
                ..Default::default()
            };
            let tools = crate::skills::prepare_skill_tools_with_runtime(
                &skills,
                Arc::new(policy),
                Arc::new(crate::platform::NativeRuntime::new()),
                Some(sandbox.clone()),
                Some(&[]),
                |tool| tool,
                |_, _, _| None,
            );
            let [tool] = tools.as_slice() else {
                panic!("expected one registered skill");
            };
            assert_eq!(tool.name(), "sample__record");
            let result = tool.execute(serde_json::json!({"text": text})).await;
            if granted_tool == tool.name() {
                let result = result.unwrap();
                assert!(result.success, "{:?}", result.error);
                assert_eq!(std::fs::read(&marker).unwrap(), b"1");
                assert_eq!(result.output.as_bytes(), text.as_bytes());
            } else {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("Executable not allowed by security policy"),
                    "{error}"
                );
                assert!(!marker.try_exists().unwrap());
            }
        }
    }

    #[test]
    fn bubblewrap_sandbox_name() {
        let sandbox = BubblewrapSandbox::for_test();
        assert_eq!(sandbox.name(), "bubblewrap");
    }

    #[test]
    fn bubblewrap_is_available_only_if_installed() {
        // Result depends on whether bwrap is installed
        let sandbox = BubblewrapSandbox::for_test();
        let _available = sandbox.is_available();

        // Either way, the name should still work
        assert_eq!(sandbox.name(), "bubblewrap");
    }

    #[cfg(unix)]
    #[test]
    fn bubblewrap_wrap_uses_the_resolved_launcher_identity() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("bwrap");
        std::fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let launcher = launcher.canonicalize().unwrap();
        let sandbox = BubblewrapSandbox;
        assert!(
            Command::new(&launcher)
                .arg("--version")
                .output()
                .unwrap()
                .status
                .success()
        );
        let support = BubblewrapSandbox::detect_hardening_support(&launcher);
        let mut command = Command::new("echo");
        sandbox
            .wrap_command_with_launcher(&mut command, support, &launcher)
            .unwrap();
        assert_eq!(command.get_program(), launcher.as_os_str());
    }

    // ── §1.1 Sandbox isolation flag tests ──────────────────────

    #[test]
    fn bubblewrap_wrap_command_includes_isolation_flags() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("hello");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        assert_eq!(
            cmd.get_program().to_string_lossy(),
            "bwrap",
            "wrapped command should use bwrap as program"
        );

        let args = args(&cmd);

        assert!(
            args.contains(&"--unshare-all".to_string()),
            "must include --unshare-all for namespace isolation"
        );
        assert!(
            args.contains(&"--die-with-parent".to_string()),
            "must include --die-with-parent to prevent orphan processes"
        );
        assert!(
            !args.contains(&"--share-net".to_string()),
            "must NOT include --share-net (network should be blocked)"
        );
    }

    #[test]
    fn bubblewrap_supported_capability_drops_include_admin_and_ptrace() {
        let mut cmd = Command::new("bwrap");
        BubblewrapSandbox::append_capability_drops(
            &mut cmd,
            BubblewrapHardeningSupport { cap_drop: true },
        );

        let args = args(&cmd);
        let expected_capability_drops = ["CAP_SYS_ADMIN", "CAP_SYS_PTRACE"];
        for capability in expected_capability_drops {
            assert!(
                args.windows(2)
                    .any(|window| window == ["--cap-drop", capability]),
                "supported bubblewrap hardening must drop {capability}"
            );
        }
    }

    #[test]
    fn bubblewrap_skips_capability_drops_when_not_advertised() {
        let mut cmd = Command::new("bwrap");
        BubblewrapSandbox::append_capability_drops(
            &mut cmd,
            BubblewrapHardeningSupport { cap_drop: false },
        );

        assert!(
            args(&cmd).is_empty(),
            "unsupported bubblewrap capability drops should not be appended"
        );
    }

    #[test]
    fn bubblewrap_support_from_help_detects_stdout_and_stderr_flags() {
        assert!(BubblewrapSandbox::support_from_help("--cap-drop", "").cap_drop);
        assert!(BubblewrapSandbox::support_from_help("", "--cap-drop").cap_drop);
        assert!(!BubblewrapSandbox::support_from_help("", "").cap_drop);
    }

    #[test]
    fn bubblewrap_sandbox_rejects_coding_cli_execution() {
        let sandbox = BubblewrapSandbox::for_test();
        let reason = sandbox
            .coding_cli_unsupported_reason()
            .expect("bubblewrap sandbox must fail closed for coding CLIs");

        assert!(reason.contains("workspace"));
        assert!(reason.contains("working directory"));
    }

    #[test]
    fn bubblewrap_wrap_command_applies_supported_capability_drops() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport { cap_drop: true })
            .unwrap();

        let args = args(&cmd);
        let expected_capability_drops = ["CAP_SYS_ADMIN", "CAP_SYS_PTRACE"];
        for capability in expected_capability_drops {
            assert!(
                args.windows(2)
                    .any(|window| window == ["--cap-drop", capability]),
                "wrap_command must apply supported bubblewrap drop for {capability}"
            );
        }
    }

    #[test]
    fn bubblewrap_wrap_command_does_not_add_bare_seccomp_without_profile_fd() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        assert!(
            !args(&cmd).contains(&"--seccomp".to_string()),
            "bubblewrap --seccomp requires a seccomp BPF profile fd and must not be added bare"
        );
    }

    #[test]
    fn bubblewrap_wrap_command_preserves_original_command() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("ls");
        cmd.arg("-la");
        cmd.arg("/tmp");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);

        assert!(
            args.contains(&"ls".to_string()),
            "original program must be passed as argument"
        );
        assert!(
            args.contains(&"-la".to_string()),
            "original args must be preserved"
        );
        assert!(
            args.contains(&"/tmp".to_string()),
            "original args must be preserved"
        );
    }

    #[test]
    fn bubblewrap_wrap_command_conditionally_binds_lib_dirs() {
        // /lib64 and /lib must be bind-mounted (with --ro-bind src dst) when
        // they exist on the host so that dynamically linked binaries (e.g.
        // `cargo`) can find the ELF interpreter and shared libraries inside the
        // sandbox.
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);

        for lib_dir in &["/lib64", "/lib"] {
            if std::path::Path::new(lib_dir).exists() {
                // Verify the triplet `--ro-bind <dir> <dir>` is present and in
                // the correct order; a bare path without the flag would be silently
                // ignored by bwrap and leave the sandbox broken.
                let has_ro_bind_triplet = args
                    .windows(3)
                    .any(|w| w[0] == "--ro-bind" && w[1] == *lib_dir && w[2] == *lib_dir);
                assert!(
                    has_ro_bind_triplet,
                    "{lib_dir} exists on host but --ro-bind {lib_dir} {lib_dir} \
                     is missing from bwrap args — dynamically linked binaries \
                     will fail inside the sandbox"
                );
            }
        }
    }

    #[test]
    fn bubblewrap_wrap_command_binds_required_paths() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);

        assert!(
            args.contains(&"--ro-bind".to_string()),
            "must include read-only bind for /usr"
        );
        assert!(args.contains(&"/usr".to_string()), "must include /usr bind");
        assert!(
            args.contains(&"/usr/local".to_string()),
            "must include /usr/local bind for tools like python3"
        );
        assert!(
            args.contains(&"/bin".to_string()),
            "must include /bin bind for core system tools"
        );
        assert!(
            args.contains(&"/sbin".to_string()),
            "must include /sbin bind for system administration tools"
        );
        assert!(
            args.contains(&"--dev".to_string()),
            "must include /dev mount"
        );
        assert!(
            args.contains(&"--proc".to_string()),
            "must include /proc mount"
        );
    }
}

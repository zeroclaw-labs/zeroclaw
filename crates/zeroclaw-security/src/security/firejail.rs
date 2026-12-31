//! Firejail sandbox (Linux user-space sandboxing)
//! Firejail is a SUID sandbox program that Linux applications use to sandbox themselves.

use crate::security::traits::Sandbox;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use zeroclaw_config::platform::resolve_executable;

#[derive(Debug, Clone, Copy, Default)]
struct FirejailHardeningSupport {
    seccomp: bool,
    caps_drop: bool,
    noroot: bool,
}

/// Firejail options that would undo what the wrapper itself relies on: its
/// own profile and home handling (`--noprofile`, `--private=home`), an
/// option-filter that can drop the wrapper's flags, a debugger escape from
/// seccomp, or joining another sandbox instead of starting this one.
const CONFLICTING_EXTRA_ARGS: &[&str] = &[
    "--profile",
    "--include",
    "--ignore",
    "--private",
    "--allow-debuggers",
    "--join",
    "--join-or-start",
    "--join-network",
    "--join-filesystem",
    // Chroot mode clears Firejail's `--noroot` and skips the private home
    // setup, so it would undo the wrapper's `--noroot` and `--private=home`.
    "--chroot",
];

/// Prefix of the Firejail options that re-expose host devices or the host
/// `/dev/shm` "even with `--private-dev`" (`--keep-dev-shm`,
/// `--keep-dev-ntsync`, `--keep-dev-tpm`, ...). The wrapper always passes
/// `--private-dev`, so any of these would weaken its device baseline.
const PRIVATE_DEV_OVERRIDE_PREFIX: &str = "--keep-dev-";

/// Firejail sandbox backend for Linux
#[derive(Debug, Clone, Default)]
pub struct FirejailSandbox {
    /// Validated `firejail_args`, passed after the wrapper's own flags and
    /// before the wrapped invocation.
    extra_args: Vec<OsString>,
}

impl FirejailSandbox {
    /// Create a new Firejail sandbox
    pub fn new() -> std::io::Result<Self> {
        Self::with_args(&[])
    }

    /// Create a Firejail sandbox that also passes the configured
    /// `firejail_args`. An argument that is not a single `--option[=value]`
    /// Firejail option, or that conflicts with the wrapper, is an
    /// `InvalidInput` error rather than being dropped.
    pub fn with_args(args: &[String]) -> std::io::Result<Self> {
        let sandbox = Self {
            extra_args: Self::validate_extra_args(args)?,
        };
        sandbox.version_launcher()?;
        Ok(sandbox)
    }

    /// Check configured `firejail_args` without probing for Firejail.
    pub fn validate_extra_args(args: &[String]) -> std::io::Result<Vec<OsString>> {
        let invalid = |key: &str, extra: &[(&str, &str)]| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                zeroclaw_i18n::get_required_cli_string_with_args(key, extra),
            )
        };
        args.iter()
            .map(|arg| {
                if arg.trim().is_empty() {
                    return Err(invalid("cli-security-firejail-args-error-empty", &[]));
                }
                let quoted = format!("{arg:?}");
                if arg != arg.trim() {
                    return Err(invalid(
                        "cli-security-firejail-args-error-whitespace",
                        &[("arg", &quoted)],
                    ));
                }
                let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
                if !Self::is_option_name(name) {
                    return Err(invalid(
                        "cli-security-firejail-args-error-not-option",
                        &[("arg", &quoted)],
                    ));
                }
                if CONFLICTING_EXTRA_ARGS.contains(&name)
                    || name.starts_with(PRIVATE_DEV_OVERRIDE_PREFIX)
                    || arg == "--seccomp-error-action=log"
                {
                    return Err(invalid(
                        "cli-security-firejail-args-error-conflict",
                        &[("name", name)],
                    ));
                }
                Ok(OsString::from(arg))
            })
            .collect()
    }

    /// `--name` where `name` is one or more dot-separated segments (as in
    /// `--seccomp.block-secondary` or `--caps.drop`), each starting with an
    /// ASCII letter or digit and made of the characters Firejail option names
    /// use; a value may only follow after `=`. This is only the name grammar:
    /// conflicts with the wrapper are checked separately.
    fn is_option_name(name: &str) -> bool {
        name.strip_prefix("--").is_some_and(|rest| {
            rest.split('.').all(|segment| {
                segment.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && segment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
        })
    }

    /// Probe if Firejail is available (for auto-detection)
    pub fn probe() -> std::io::Result<Self> {
        Self::new()
    }

    fn resolve_launcher() -> std::io::Result<PathBuf> {
        resolve_executable(OsStr::new("firejail")).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Firejail launcher could not be resolved: {error}"),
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
                        "Firejail launcher at {} could not be probed: {error}",
                        launcher.display()
                    ),
                )
            })?;
        if !output.status.success() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Firejail launcher at {} is unavailable", launcher.display()),
            ));
        }

        Ok(launcher)
    }

    fn detect_hardening_support(launcher: &std::path::Path) -> FirejailHardeningSupport {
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
        Self::default()
    }

    fn support_from_help(stdout: &str, stderr: &str) -> FirejailHardeningSupport {
        let contains = |flag| stdout.contains(flag) || stderr.contains(flag);

        FirejailHardeningSupport {
            seccomp: contains("--seccomp"),
            caps_drop: contains("--caps.drop"),
            noroot: contains("--noroot"),
        }
    }

    fn log_incomplete_hardening_support(support: FirejailHardeningSupport) {
        if support.seccomp && support.caps_drop && support.noroot {
            return;
        }

        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "backend": "firejail",
                    "seccomp": support.seccomp,
                    "caps_drop": support.caps_drop,
                    "noroot": support.noroot,
                })),
            "firejail sandbox hardening support is incomplete"
        );
    }

    fn append_hardening_flags(cmd: &mut Command, support: FirejailHardeningSupport) {
        if support.seccomp {
            cmd.arg("--seccomp");
        }

        if support.caps_drop {
            cmd.arg("--caps.drop=all");
        }

        if support.noroot {
            cmd.arg("--noroot");
        }
    }

    #[cfg(test)]
    fn wrap_command_with_support(
        &self,
        cmd: &mut Command,
        support: FirejailHardeningSupport,
    ) -> std::io::Result<()> {
        self.wrap_command_with_launcher(cmd, support, Path::new("firejail"))
    }

    fn wrap_command_with_launcher(
        &self,
        cmd: &mut Command,
        support: FirejailHardeningSupport,
        launcher: &Path,
    ) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, None)?;
        self.wrap_invocation(cmd, support, launcher, &invocation)
    }

    fn wrap_invocation(
        &self,
        cmd: &mut Command,
        support: FirejailHardeningSupport,
        launcher: &Path,
        invocation: &[OsString],
    ) -> std::io::Result<()> {
        // Firejail stops parsing its own options at the first token without a
        // leading '-', so only the wrapped program slot could be misread as a
        // Firejail flag. Refuse a dash-led program instead of adding `--`:
        // in Firejail `--` also switches from direct execvp to running the
        // command through the passwd shell (`/sbin/nologin` for the service
        // account), which would break execution and add an unchecked parse.
        if invocation
            .first()
            .is_some_and(|program| program.as_encoded_bytes().starts_with(b"-"))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to sandbox a program name starting with '-'",
            ));
        }

        let current_dir = cmd.get_current_dir().map(std::path::Path::to_path_buf);

        // Build firejail wrapper with security flags
        let mut firejail_cmd = Command::new(launcher);
        firejail_cmd.args([
            "--private=home", // New home directory
            "--private-dev",  // Minimal /dev
            "--nosound",      // No audio
            "--no3d",         // No 3D acceleration
            "--novideo",      // No video devices
            "--noinput",      // No input devices
            "--notv",         // No TV devices
            "--noprofile",    // Skip profile loading
            "--quiet",        // Suppress warnings
        ]);
        Self::append_hardening_flags(&mut firejail_cmd, support);
        // Configured firejail_args: options for Firejail, so they go before
        // the wrapped command rather than becoming its arguments.
        firejail_cmd.args(&self.extra_args);

        // Add the original command
        firejail_cmd.args(invocation);
        if let Some(current_dir) = current_dir {
            firejail_cmd.current_dir(current_dir);
        }

        // Replace the command
        *cmd = firejail_cmd;
        Ok(())
    }
}

impl Sandbox for FirejailSandbox {
    fn wrap_shell_command(
        &self,
        cmd: &mut Command,
        shell_program: Option<&OsStr>,
    ) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, shell_program)?;
        let launcher = Self::resolve_launcher()?;
        let support = Self::detect_hardening_support(&launcher);
        self.wrap_invocation(cmd, support, &launcher, &invocation)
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
        "firejail"
    }

    fn description(&self) -> &str {
        "Linux user-space sandbox (requires firejail to be installed)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firejail_shell_identity_survives_replacing_wrapper() {
        let mut cmd = Command::new("/usr/bin/busybox");
        cmd.args(["-c", "printf '%s' \"$0\""]).current_dir("/tmp");
        let invocation =
            crate::security::shell_identity::invocation_with(&cmd, Some(OsStr::new("sh")), || {
                Ok(PathBuf::from("/usr/bin/env"))
            })
            .unwrap();
        FirejailSandbox::for_test()
            .wrap_invocation(
                &mut cmd,
                FirejailHardeningSupport::default(),
                Path::new("/usr/bin/firejail"),
                &invocation,
            )
            .unwrap();
        assert_eq!(cmd.get_program(), "/usr/bin/firejail");
        assert!(
            cmd.get_args().collect::<Vec<_>>().ends_with(
                &invocation
                    .iter()
                    .map(OsString::as_os_str)
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp")));
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|s| s.to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn firejail_sandbox_name() {
        assert_eq!(FirejailSandbox::for_test().name(), "firejail");
    }

    #[test]
    fn firejail_description_mentions_dependency() {
        let sandbox = FirejailSandbox::for_test();
        let desc = sandbox.description();
        assert!(desc.contains("firejail"));
    }

    #[test]
    fn firejail_new_fails_if_not_installed() {
        // This will fail unless firejail is actually installed
        let result = FirejailSandbox::new();
        match result {
            Ok(_) => println!("Firejail is installed"),
            Err(e) => assert!(
                e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::Unsupported
            ),
        }
    }

    #[test]
    fn firejail_wrap_command_prepends_firejail() {
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("test");

        // Note: wrap_command will fail if firejail isn't installed,
        // but we can still test the logic structure
        let _ = sandbox.wrap_command(&mut cmd);

        // After wrapping, the program should be firejail
        if sandbox.is_available() {
            let expected_launcher = FirejailSandbox::resolve_launcher().unwrap();
            assert_eq!(cmd.get_program(), expected_launcher.as_os_str());
        }
    }

    #[test]
    fn firejail_wrap_command_preserves_current_dir() {
        let sandbox = FirejailSandbox::for_test();
        let workspace = std::env::temp_dir().join("zeroclaw-firejail-workspace");
        let mut cmd = Command::new("echo");
        cmd.current_dir(&workspace).arg("test");

        sandbox
            .wrap_command_with_support(&mut cmd, FirejailHardeningSupport::default())
            .unwrap();

        assert_eq!(cmd.get_current_dir(), Some(workspace.as_path()));
    }

    #[cfg(unix)]
    #[test]
    fn firejail_wrap_uses_the_resolved_launcher_identity() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("firejail");
        // Copy an existing binary from a child so this process never writes a
        // fresh executable, and `--version` still succeeds.
        let copied = Command::new("/bin/sh")
            .args(["-c", r#"cp "$1" "$2" && chmod 755 "$2""#, "sh"])
            .arg("/usr/bin/true")
            .arg(&launcher)
            .status()
            .unwrap();
        assert!(copied.success(), "copy firejail launcher fixture");
        let launcher = launcher.canonicalize().unwrap();
        let sandbox = FirejailSandbox::for_test();
        assert!(
            Command::new(&launcher)
                .arg("--version")
                .output()
                .unwrap()
                .status
                .success()
        );
        let support = FirejailSandbox::detect_hardening_support(&launcher);
        let mut command = Command::new("echo");
        sandbox
            .wrap_command_with_launcher(&mut command, support, &launcher)
            .unwrap();
        assert_eq!(command.get_program(), launcher.as_os_str());
    }

    // ── §1.1 Sandbox isolation flag tests ──────────────────────

    #[test]
    fn firejail_wrap_command_includes_all_security_flags() {
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("test");
        sandbox
            .wrap_command_with_support(&mut cmd, FirejailHardeningSupport::default())
            .unwrap();

        assert_eq!(
            cmd.get_program().to_string_lossy(),
            "firejail",
            "wrapped command should use firejail as program"
        );

        let args = args(&cmd);

        let expected_flags = [
            "--private=home",
            "--private-dev",
            "--nosound",
            "--no3d",
            "--novideo",
            "--noinput",
            "--notv",
            "--noprofile",
            "--quiet",
        ];

        for flag in &expected_flags {
            assert!(
                args.contains(&flag.to_string()),
                "must include security flag: {flag}"
            );
        }
        assert!(
            !args.contains(&"--nowheel".to_string()),
            "--nowheel is not a Firejail option; input devices are disabled with --noinput"
        );
    }

    #[test]
    fn firejail_supported_hardening_flags_include_seccomp_cap_drop_and_noroot() {
        let mut cmd = Command::new("firejail");
        FirejailSandbox::append_hardening_flags(
            &mut cmd,
            FirejailHardeningSupport {
                seccomp: true,
                caps_drop: true,
                noroot: true,
            },
        );

        let args = args(&cmd);
        assert!(
            args.windows(3)
                .any(|window| window == ["--seccomp", "--caps.drop=all", "--noroot"]),
            "supported firejail hardening flags must be appended together"
        );
    }

    #[test]
    fn firejail_support_from_help_detects_stdout_and_stderr_flags() {
        let support = FirejailSandbox::support_from_help("--seccomp --caps.drop", "--noroot");

        assert!(support.seccomp);
        assert!(support.caps_drop);
        assert!(support.noroot);
    }

    #[test]
    fn firejail_wrap_command_applies_supported_hardening_flags() {
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("test");
        sandbox
            .wrap_command_with_support(
                &mut cmd,
                FirejailHardeningSupport {
                    seccomp: true,
                    caps_drop: true,
                    noroot: true,
                },
            )
            .unwrap();

        let args = args(&cmd);
        let expected_flags = ["--seccomp", "--caps.drop=all", "--noroot"];
        for flag in expected_flags {
            assert!(
                args.contains(&flag.to_string()),
                "wrap_command must apply supported hardening flag: {flag}"
            );
        }
    }

    #[test]
    fn firejail_skips_unadvertised_hardening_flags() {
        let mut cmd = Command::new("firejail");
        FirejailSandbox::append_hardening_flags(
            &mut cmd,
            FirejailHardeningSupport {
                seccomp: true,
                caps_drop: false,
                noroot: true,
            },
        );

        let args = args(&cmd);
        assert!(args.contains(&"--seccomp".to_string()));
        assert!(!args.contains(&"--caps.drop=all".to_string()));
        assert!(args.contains(&"--noroot".to_string()));
    }

    #[test]
    fn firejail_wrap_command_preserves_original_command() {
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("ls");
        cmd.arg("-la");
        cmd.arg("/workspace");
        sandbox
            .wrap_command_with_support(&mut cmd, FirejailHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);

        assert!(
            !args.iter().any(|a| a == "--"),
            "must not insert '--': Firejail would run the command via the passwd shell"
        );
        assert!(
            args.contains(&"ls".to_string()),
            "original program must be passed as argument"
        );
        assert!(
            args.contains(&"-la".to_string()),
            "original args must be preserved"
        );
        assert!(
            args.contains(&"/workspace".to_string()),
            "original args must be preserved"
        );
    }

    #[test]
    fn firejail_wrap_rejects_dash_led_program_to_prevent_option_injection() {
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("--join=existing-sandbox");
        cmd.arg("--noprofile");
        let error = sandbox
            .wrap_command_with_support(&mut cmd, FirejailHardeningSupport::default())
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            cmd.get_program(),
            "--join=existing-sandbox",
            "rejected command must be left untouched"
        );
        assert_eq!(args(&cmd), vec!["--noprofile".to_string()]);
    }

    // ── firejail_args ──────────────────────────────────────────

    #[test]
    fn firejail_wrap_passes_configured_args_before_the_wrapped_command() {
        let sandbox = FirejailSandbox {
            extra_args: FirejailSandbox::validate_extra_args(&[
                "--net=none".to_string(),
                "--private-tmp".to_string(),
            ])
            .unwrap(),
        };
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("payload");
        sandbox
            .wrap_command_with_support(&mut cmd, FirejailHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("{flag} missing from {args:?}"))
        };
        assert!(
            at("--quiet") < at("--net=none"),
            "after the wrapper's flags: {args:?}"
        );
        assert_eq!(
            at("--net=none") + 1,
            at("--private-tmp"),
            "in configured order: {args:?}"
        );
        assert!(
            at("--private-tmp") < at("payload"),
            "Firejail options, not arguments of the wrapped command: {args:?}"
        );
    }

    #[test]
    fn firejail_wrap_without_configured_args_is_unchanged() {
        let mut plain = Command::new("/bin/echo");
        FirejailSandbox::for_test()
            .wrap_command_with_support(&mut plain, FirejailHardeningSupport::default())
            .unwrap();
        let mut empty = Command::new("/bin/echo");
        FirejailSandbox {
            extra_args: FirejailSandbox::validate_extra_args(&[]).unwrap(),
        }
        .wrap_command_with_support(&mut empty, FirejailHardeningSupport::default())
        .unwrap();
        assert_eq!(args(&plain), args(&empty));
    }

    #[test]
    fn firejail_accepts_single_options_with_and_without_values() {
        let accepted = FirejailSandbox::validate_extra_args(&[
            "--net=none".to_string(),
            "--private-tmp".to_string(),
            "--rlimit-as=1g".to_string(),
            "--env=GREETING=hello world".to_string(),
        ])
        .unwrap();
        assert_eq!(
            accepted,
            [
                "--net=none",
                "--private-tmp",
                "--rlimit-as=1g",
                "--env=GREETING=hello world"
            ]
        );
    }

    #[test]
    fn firejail_rejects_args_that_are_not_options_or_undo_the_wrapper() {
        for bad in [
            "",
            "  ",
            "--",
            "none",
            "-q",
            " --net=none",
            "--net=none ",
            "--private",
            "--private=/home/user",
            "--profile=/etc/firejail/default.profile",
            "--include=/tmp/x.inc",
            "--ignore=noroot",
            "--allow-debuggers",
            "--join=1234",
            "--join-or-start=work",
            "--net none",
            "--=x",
            "---net=none",
            "--net\tnone",
        ] {
            let error =
                FirejailSandbox::validate_extra_args(&["--net=none".to_string(), bad.to_string()])
                    .expect_err(bad);
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(
                error.to_string().contains("firejail_args"),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn firejail_rejects_seccomp_log_action_that_allows_blocked_syscalls() {
        for args in [
            vec!["--seccomp-error-action=log"],
            vec!["--net=none", "--seccomp-error-action=log"],
            vec!["--seccomp-error-action=log", "--seccomp.block-secondary"],
        ] {
            let configured: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            let error = FirejailSandbox::validate_extra_args(&configured).expect_err("log action");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("--seccomp-error-action"));
        }
    }

    #[test]
    fn firejail_accepts_seccomp_deny_actions_with_independent_restrictions() {
        for action in ["kill", "EPERM"] {
            let configured = [
                "--net=none".to_string(),
                "--seccomp.block-secondary".to_string(),
                format!("--seccomp-error-action={action}"),
            ];
            let accepted = FirejailSandbox::validate_extra_args(&configured).unwrap();
            assert_eq!(
                accepted,
                configured.iter().map(OsString::from).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn firejail_rejects_chroot_because_it_disables_noroot_and_private_home() {
        for bad in ["--chroot", "--chroot=/srv/firejail-root"] {
            let error =
                FirejailSandbox::validate_extra_args(&["--net=none".to_string(), bad.to_string()])
                    .expect_err(bad);
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(error.to_string().contains("--chroot"), "{bad:?}: {error}");
        }
        // Dotted hardening options are still accepted alongside other extras.
        assert_eq!(
            FirejailSandbox::validate_extra_args(&[
                "--net=none".to_string(),
                "--seccomp.block-secondary".to_string(),
            ])
            .unwrap(),
            ["--net=none", "--seccomp.block-secondary"]
        );
    }

    #[test]
    fn firejail_rejects_args_that_reexpose_host_devices_despite_private_dev() {
        for bad in [
            "--keep-dev-shm",
            "--keep-dev-ntsync",
            "--keep-dev-tpm",
            "--keep-dev-shm=yes",
        ] {
            let error =
                FirejailSandbox::validate_extra_args(&["--net=none".to_string(), bad.to_string()])
                    .expect_err(bad);
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
            assert!(
                error.to_string().contains("--keep-dev-"),
                "{bad:?}: {error}"
            );
        }
        // An independent restriction is still accepted on its own.
        assert_eq!(
            FirejailSandbox::validate_extra_args(&["--net=none".to_string()]).unwrap(),
            ["--net=none"]
        );
    }

    #[test]
    fn firejail_accepts_dotted_options_and_passes_them_before_the_wrapped_command() {
        let sandbox = FirejailSandbox {
            extra_args: FirejailSandbox::validate_extra_args(&[
                "--seccomp.block-secondary".to_string(),
                "--net=none".to_string(),
            ])
            .unwrap(),
        };
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("payload");
        sandbox
            .wrap_command_with_support(
                &mut cmd,
                FirejailHardeningSupport {
                    seccomp: true,
                    caps_drop: true,
                    noroot: true,
                },
            )
            .unwrap();

        let args = args(&cmd);
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("{flag} missing from {args:?}"))
        };
        assert!(
            at("--seccomp") < at("--seccomp.block-secondary"),
            "the wrapper's own --seccomp stays, extras follow it: {args:?}"
        );
        assert_eq!(
            at("--seccomp.block-secondary") + 1,
            at("--net=none"),
            "in configured order: {args:?}"
        );
        assert!(
            at("--net=none") < at("payload"),
            "Firejail options, not arguments of the wrapped command: {args:?}"
        );
    }

    #[test]
    fn firejail_rejects_malformed_dotted_option_names() {
        for bad in [
            "--seccomp.",
            "--.seccomp",
            "--seccomp..block-secondary",
            "--seccomp.-block",
            "--seccomp. block",
        ] {
            let error = FirejailSandbox::validate_extra_args(&[bad.to_string()]).expect_err(bad);
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
        }
    }

    #[test]
    fn firejail_with_args_reports_rejected_args_before_probing() {
        let error = FirejailSandbox::with_args(&["--profile=x".to_string()]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

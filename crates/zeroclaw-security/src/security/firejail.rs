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
/// own profile and home handling (`--noprofile`, `--private`), an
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
    // setup, so it would undo the wrapper's `--noroot` and `--private`.
    "--chroot",
];

/// Prefix of the Firejail options that re-expose host devices or the host
/// `/dev/shm` "even with `--private-dev`" (`--keep-dev-shm`,
/// `--keep-dev-ntsync`, `--keep-dev-tpm`, ...). The wrapper always passes
/// `--private-dev`, so any of these would weaken its device baseline.
const PRIVATE_DEV_OVERRIDE_PREFIX: &str = "--keep-dev-";

fn home_dir() -> Option<PathBuf> {
    home_dir_with(
        std::env::var_os("HOME").filter(|home| !home.is_empty()),
        account_home,
    )
}

/// Resolve the home directory Firejail will hide.
///
/// Firejail reads the account home from the password database, not `$HOME`.
/// A service can therefore run with `HOME` pointing elsewhere while Firejail
/// still hides the password-database home. Compare paths against that account
/// home so a workspace under it is kept visible instead of being hidden behind
/// `--private`. The environment value is accepted only so the regression test
/// can prove it is ignored.
fn home_dir_with(
    _env_home: Option<OsString>,
    account_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    account_home()
}

/// Current user's home directory from the password database (`getpwuid_r`).
///
/// This is the directory Firejail resolves from the account, so it is the
/// source of truth for whether a path needs whitelisting. `$HOME` is not
/// interchangeable with it for a service whose environment was overridden.
fn account_home() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::{CStr, OsString};
        use std::mem::MaybeUninit;
        use std::os::unix::ffi::OsStringExt;

        const MAX_BUFFER_BYTES: usize = 1 << 20;
        let uid = unsafe { libc::getuid() };
        let suggested = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
        let mut size = usize::try_from(suggested)
            .ok()
            .filter(|size| *size > 0)
            .unwrap_or(1024);
        loop {
            let mut buffer = vec![0u8; size];
            let mut entry = MaybeUninit::<libc::passwd>::zeroed();
            let mut result = std::ptr::null_mut();
            // SAFETY: the buffer and output slot are valid for the call's
            // lifetime, and `getpwuid_r` writes only into them.
            let rc = unsafe {
                libc::getpwuid_r(
                    uid,
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr().cast::<libc::c_char>(),
                    buffer.len(),
                    &mut result,
                )
            };
            if rc == libc::ERANGE && size < MAX_BUFFER_BYTES {
                size = (size * 2).min(MAX_BUFFER_BYTES);
                continue;
            }
            if rc != 0 || result.is_null() {
                return None;
            }
            // SAFETY: `getpwuid_r` returned success and initialized `entry`.
            let entry = unsafe { entry.assume_init() };
            if entry.pw_dir.is_null() {
                return None;
            }
            // SAFETY: `pw_dir` is a NUL-terminated string owned by `entry`'s buffer.
            let bytes = unsafe { CStr::from_ptr(entry.pw_dir) }.to_bytes();
            if bytes.is_empty() {
                return None;
            }
            return Some(PathBuf::from(OsString::from_vec(bytes.to_vec())));
        }
    }
    #[cfg(not(unix))]
    {
        directories::UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
    }
}

fn absolute_path(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        std::env::current_dir().ok().map(|dir| dir.join(path))
    }
}

/// Whether `path` is inside `home`, following symlinks when both exist.
fn is_under_home(path: &Path, home: &Path) -> bool {
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolve(path).starts_with(resolve(home))
}

fn flag_with_path(name: &str, path: &Path) -> OsString {
    let mut flag = OsString::from(name);
    flag.push("=");
    flag.push(path.as_os_str());
    flag
}

/// Firejail sandbox backend for Linux
#[derive(Debug, Clone, Default)]
pub struct FirejailSandbox {
    /// Validated `firejail_args`, passed after the wrapper's own flags and
    /// before the wrapped invocation.
    extra_args: Vec<OsString>,
    /// Extra allowed writable roots that must stay visible when the temporary
    /// home hides them.
    writable_roots: Vec<PathBuf>,
    /// Extra allowed read-only roots that must stay visible, read-only, when
    /// the temporary home hides them.
    read_only_roots: Vec<PathBuf>,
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
        Self::with_args_and_roots(args, &[], &[])
    }

    /// Create a Firejail sandbox with configured `firejail_args` and the
    /// policy's extra allowed roots. Roots under the home directory are kept
    /// visible through Firejail's whitelist mode, because the temporary home
    /// would otherwise hide them.
    pub fn with_args_and_roots(
        args: &[String],
        writable_roots: &[PathBuf],
        read_only_roots: &[PathBuf],
    ) -> std::io::Result<Self> {
        let sandbox = Self {
            extra_args: Self::validate_extra_args(args)?,
            writable_roots: writable_roots.to_vec(),
            read_only_roots: read_only_roots.to_vec(),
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
        // This entry point fixes the home policy so tests do not depend on
        // where the test runner's home directory is;
        // `wrap_command_with_support_in_home` covers both home cases.
        let invocation = super::shell_identity::invocation(cmd, None)?;
        self.wrap_invocation_in_home(cmd, support, Path::new("firejail"), &invocation, None)
    }

    #[cfg(test)]
    fn wrap_command_with_support_in_home(
        &self,
        cmd: &mut Command,
        support: FirejailHardeningSupport,
        home: Option<&Path>,
    ) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, None)?;
        self.wrap_invocation_in_home(cmd, support, Path::new("firejail"), &invocation, home)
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
        self.wrap_invocation_in_home(cmd, support, launcher, invocation, home_dir().as_deref())
    }

    fn wrap_invocation_in_home(
        &self,
        cmd: &mut Command,
        support: FirejailHardeningSupport,
        launcher: &Path,
        invocation: &[OsString],
        home: Option<&Path>,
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

        let current_dir = cmd.get_current_dir().map(Path::to_path_buf);
        // A command without its own working directory inherits the process
        // working directory, which the temporary home may hide.
        let workspace = current_dir.clone().or_else(|| std::env::current_dir().ok());

        // Build firejail wrapper with security flags
        let mut firejail_cmd = Command::new(launcher);
        firejail_cmd.args(Self::home_isolation_flags(
            workspace.as_deref(),
            &self.writable_roots,
            &self.read_only_roots,
            home,
        ));
        firejail_cmd.args([
            "--private-dev", // Minimal /dev
            "--nosound",     // No audio
            "--no3d",        // No 3D acceleration
            "--novideo",     // No video devices
            "--noinput",     // No input devices
            "--notv",        // No TV devices
            "--noprofile",   // Skip profile loading
            "--quiet",       // Suppress warnings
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

    /// Home-isolation flags for one wrapped command.
    ///
    /// `--private` mounts an empty temporary filesystem over the user's home
    /// directory, which also hides a workspace or allowed root inside it: the
    /// command would write files that disappear when the sandbox exits. When
    /// any visible path is under the home directory, Firejail's whitelist mode
    /// hides the rest of the home instead. `--whitelist` keeps the workspace
    /// and writable roots visible and writable, and `--read-only` keeps
    /// read-only roots read-only. `--private` stays the baseline when every
    /// visible path is outside the home directory.
    ///
    /// Configured write-only roots are not forwarded to Firejail: it cannot
    /// grant write access without read access, so those roots stay hidden.
    fn home_isolation_flags(
        workspace: Option<&Path>,
        writable_roots: &[PathBuf],
        read_only_roots: &[PathBuf],
        home: Option<&Path>,
    ) -> Vec<OsString> {
        let Some(home) = home else {
            return vec![OsString::from("--private")];
        };

        let mut visible_writable = Vec::new();
        if let Some(workspace) = workspace
            .and_then(absolute_path)
            .filter(|path| is_under_home(path, home))
        {
            visible_writable.push(workspace);
        }
        visible_writable.extend(
            writable_roots
                .iter()
                .filter_map(|root| absolute_path(root))
                .filter(|root| is_under_home(root, home)),
        );
        let visible_read_only: Vec<PathBuf> = read_only_roots
            .iter()
            .filter_map(|root| absolute_path(root))
            .filter(|root| is_under_home(root, home))
            .collect();

        if visible_writable.is_empty() && visible_read_only.is_empty() {
            return vec![OsString::from("--private")];
        }

        let mut flags = Vec::new();
        let mut whitelisted: Vec<PathBuf> = Vec::new();
        for path in visible_writable {
            if whitelisted.contains(&path) {
                continue;
            }
            flags.push(flag_with_path("--whitelist", &path));
            whitelisted.push(path);
        }
        // Deduplicate `--read-only` on its own: a workspace the policy grants
        // read-only access to also appears in `visible_writable`, and skipping
        // it here would leave it writable.
        let mut read_only_seen: Vec<PathBuf> = Vec::new();
        for path in visible_read_only {
            if read_only_seen.contains(&path) {
                continue;
            }
            read_only_seen.push(path.clone());
            if !whitelisted.contains(&path) {
                flags.push(flag_with_path("--whitelist", &path));
                whitelisted.push(path.clone());
            }
            flags.push(flag_with_path("--read-only", &path));
        }
        flags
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
            "--private",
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
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--private=home" || arg.starts_with("--private=")),
            "--private=home resolves relative to the working directory; use --private or --whitelist"
        );
    }

    #[test]
    fn firejail_whitelists_workspace_under_home_instead_of_private_home() {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("agents/a/workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("test").current_dir(&workspace);

        sandbox
            .wrap_command_with_support_in_home(
                &mut cmd,
                FirejailHardeningSupport::default(),
                Some(home.path()),
            )
            .unwrap();

        let args = args(&cmd);
        assert!(
            args.contains(&format!("--whitelist={}", workspace.display())),
            "workspace under home must stay visible: {args:?}"
        );
        assert!(
            !args.contains(&"--private".to_string()),
            "--private would hide the workspace under home: {args:?}"
        );
        assert!(!args.iter().any(|arg| arg.starts_with("--private=")));
    }

    #[test]
    fn firejail_uses_private_home_when_workspace_is_outside_home() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("test").current_dir(workspace.path());

        sandbox
            .wrap_command_with_support_in_home(
                &mut cmd,
                FirejailHardeningSupport::default(),
                Some(home.path()),
            )
            .unwrap();

        let args = args(&cmd);
        assert!(
            args.contains(&"--private".to_string()),
            "workspace outside home keeps the private home: {args:?}"
        );
        assert!(!args.iter().any(|arg| arg.starts_with("--whitelist")));
    }

    #[test]
    fn workspace_under_account_home_stays_visible_when_env_home_points_elsewhere() {
        let account_home = tempfile::tempdir().unwrap();
        let env_home = tempfile::tempdir().unwrap();
        let workspace = account_home.path().join("agents/a/workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let resolved_home = home_dir_with(Some(env_home.path().as_os_str().to_os_string()), || {
            Some(account_home.path().to_path_buf())
        });
        assert_eq!(
            resolved_home.as_deref(),
            Some(account_home.path()),
            "isolated account home must win over the environment HOME"
        );

        let sandbox = FirejailSandbox::for_test();
        let mut cmd = Command::new("echo");
        cmd.arg("test").current_dir(&workspace);
        sandbox
            .wrap_command_with_support_in_home(
                &mut cmd,
                FirejailHardeningSupport::default(),
                resolved_home.as_deref(),
            )
            .unwrap();

        let args = args(&cmd);
        assert!(
            args.contains(&format!("--whitelist={}", workspace.display())),
            "workspace under the account home must stay visible: {args:?}"
        );
        assert!(
            !args.contains(&"--private".to_string()),
            "the account home is the isolation boundary, not the environment HOME: {args:?}"
        );
    }

    #[test]
    fn firejail_whitelists_allowed_roots_under_home_and_keeps_read_only_roots_read_only() {
        let home = tempfile::tempdir().unwrap();
        let writable_root = home.path().join("shared/writable");
        let read_only_root = home.path().join("shared/read-only");
        std::fs::create_dir_all(&writable_root).unwrap();
        std::fs::create_dir_all(&read_only_root).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sandbox = FirejailSandbox {
            extra_args: Vec::new(),
            writable_roots: vec![writable_root.clone(), outside.path().to_path_buf()],
            read_only_roots: vec![read_only_root.clone()],
        };
        let mut cmd = Command::new("echo");
        cmd.arg("test").current_dir(outside.path());

        sandbox
            .wrap_command_with_support_in_home(
                &mut cmd,
                FirejailHardeningSupport::default(),
                Some(home.path()),
            )
            .unwrap();

        let args = args(&cmd);
        assert!(
            args.contains(&format!("--whitelist={}", writable_root.display())),
            "writable root under home must stay visible: {args:?}"
        );
        assert!(
            args.contains(&format!("--whitelist={}", read_only_root.display())),
            "read-only root under home must stay visible: {args:?}"
        );
        assert!(
            args.contains(&format!("--read-only={}", read_only_root.display())),
            "read-only root must stay read-only: {args:?}"
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains(&outside.path().display().to_string())),
            "roots outside home need no flag: {args:?}"
        );
        assert!(!args.contains(&"--private".to_string()));
    }

    #[test]
    fn firejail_keeps_a_read_only_workspace_under_home_read_only() {
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("agents/a/workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let sandbox = FirejailSandbox {
            extra_args: Vec::new(),
            writable_roots: Vec::new(),
            read_only_roots: vec![workspace.clone()],
        };
        let mut cmd = Command::new("echo");
        cmd.arg("test").current_dir(&workspace);

        sandbox
            .wrap_command_with_support_in_home(
                &mut cmd,
                FirejailHardeningSupport::default(),
                Some(home.path()),
            )
            .unwrap();

        let args = args(&cmd);
        let whitelist = format!("--whitelist={}", workspace.display());
        assert_eq!(
            args.iter().filter(|arg| *arg == &whitelist).count(),
            1,
            "workspace whitelist must appear once: {args:?}"
        );
        assert!(
            args.contains(&format!("--read-only={}", workspace.display())),
            "a read-only workspace must stay read-only: {args:?}"
        );
    }

    #[test]
    fn home_dir_uses_the_account_home_and_ignores_home_env() {
        let account_home = PathBuf::from("/account/home");
        assert_eq!(
            home_dir_with(None, || Some(account_home.clone())),
            Some(account_home.clone())
        );
        assert_eq!(
            home_dir_with(Some(OsString::from("/env/home")), || Some(
                account_home.clone()
            )),
            Some(account_home)
        );
        assert_eq!(
            home_dir_with(Some(OsString::from("/env/home")), || None),
            None,
            "an environment HOME must not be used when the account home is unavailable"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn account_home_lookup_resolves_the_current_user() {
        let home = account_home().expect("current Linux user must have a password-database home");
        assert!(
            home.is_absolute(),
            "password-database home must be an absolute path: {home:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn firejail_live_run_keeps_workspace_files_under_home() {
        let Ok(sandbox) = FirejailSandbox::new() else {
            eprintln!("skipping live Firejail run: firejail is not available");
            return;
        };
        let probe = Command::new("firejail")
            .args(["--noprofile", "--quiet", "true"])
            .output();
        if !probe.is_ok_and(|output| output.status.success()) {
            eprintln!("skipping live Firejail run: firejail cannot start a sandbox here");
            return;
        }
        let Some(home) = home_dir() else {
            eprintln!("skipping live Firejail run: HOME is not set");
            return;
        };
        let workspace = tempfile::Builder::new()
            .prefix("zeroclaw-firejail-home-")
            .tempdir_in(&home)
            .expect("create workspace under home");
        std::fs::write(workspace.path().join("existing.txt"), "existing").unwrap();

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "cat existing.txt && echo new > made.txt"])
            .current_dir(workspace.path());
        sandbox.wrap_command(&mut cmd).expect("wrap command");
        let output = cmd.output().expect("run sandboxed command");

        assert!(
            output.status.success(),
            "sandboxed command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("existing"),
            "workspace file must be readable: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("made.txt"))
                .expect("file written inside the sandbox must remain in the workspace")
                .trim(),
            "new"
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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

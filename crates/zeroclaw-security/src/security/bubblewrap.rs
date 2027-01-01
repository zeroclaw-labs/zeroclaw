//! Bubblewrap sandbox (user namespaces for Linux/macOS)

use crate::security::traits::Sandbox;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use zeroclaw_config::platform::resolve_executable;

const CAPABILITY_DROPS: &[&str] = &["CAP_SYS_ADMIN", "CAP_SYS_PTRACE"];

/// Read-only system paths a wrapped command needs to resolve its own
/// interpreter and the account it runs as.
///
/// Each is bound only when it exists, because availability is decided by
/// building this very bind set: a host without `/usr/local` or without a
/// loader cache would otherwise make `bwrap` die on "Can't find source path",
/// report the backend unavailable, and leave `auto` with no sandbox on exactly
/// the hosts this backend was added for. `/usr`, `/dev`, `/proc` and `/tmp`
/// stay mandatory — a system missing those has no namespace to offer.
///
/// `/etc/ld.so.cache` belongs here with the interpreter: a binary linked
/// against a library registered through `/etc/ld.so.conf.d` cannot be resolved
/// without it, and the file is an index of paths rather than a credential.
///
/// The `/etc` entries are listed one by one on purpose. `/etc` as a whole is
/// never bound: it carries every service's credentials, and Landlock next door
/// refuses even `/etc/pki` wholesale because `/etc/pki/tls/private` holds
/// server private keys. The namespace also unshares the network, so the TLS
/// trust store and `resolv.conf` would buy nothing here. What a local command
/// does need is user and group lookup, the NSS configuration that drives it,
/// the alternatives symlink farm its interpreter may be reached through, and
/// the local timezone.
const SYSTEM_READ_ONLY_PATHS: &[&str] = &[
    "/usr/local",
    "/bin",
    "/sbin",
    "/lib64",
    "/lib",
    "/etc/ld.so.cache",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/alternatives",
    "/etc/localtime",
];

const WRITE_ONLY_ROOTS_UNSUPPORTED: &str = "bubblewrap cannot express write-only roots: every bind flag grants read access, so allowed_roots_write_only has no faithful translation";

#[derive(Debug, Clone, Copy, Default)]
struct BubblewrapHardeningSupport {
    cap_drop: bool,
}

/// Bubblewrap sandbox backend.
///
/// Deliberately not `Default`: `with_roots` is the only constructor that
/// yields a backend commands may be wrapped with, and a default-built backend
/// would be exactly the state this type exists to prevent — no workspace
/// bound, the write-only refusal skipped and the namespace never probed.
/// `for_capability_checks` builds that same bare state on purpose, for callers
/// that only ask what every bubblewrap backend declares.
#[derive(Debug, Clone)]
pub struct BubblewrapSandbox {
    workspace_dir: Option<PathBuf>,
    allowed_roots: Vec<PathBuf>,
    allowed_roots_read_only: Vec<PathBuf>,
}

impl BubblewrapSandbox {
    /// Create a bubblewrap sandbox bound to the workspace plus the extra
    /// allowed-roots tiers from `SecurityPolicy`. The mount namespace starts
    /// out with system roots only, so a directory the application layer
    /// permits stays invisible inside unless it is bound here.
    ///
    /// `allowed_roots_write_only` has no faithful translation: `--bind` grants
    /// read and write together and bubblewrap has no write-only bind. Binding
    /// such a root read-write would hand out the read access the policy
    /// withheld, so the backend refuses the whole configuration instead and
    /// auto-selection moves on with the reason named.
    pub fn with_roots(
        workspace_dir: Option<PathBuf>,
        allowed_roots: Vec<PathBuf>,
        allowed_roots_read_only: Vec<PathBuf>,
        allowed_roots_write_only: Vec<PathBuf>,
    ) -> std::io::Result<Self> {
        if !allowed_roots_write_only.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                WRITE_ONLY_ROOTS_UNSUPPORTED,
            ));
        }

        let sandbox = Self {
            workspace_dir,
            allowed_roots,
            allowed_roots_read_only,
        };
        sandbox.probe_namespace()?;
        Ok(sandbox)
    }

    /// A backend that binds nothing and has not entered its namespace, for
    /// asking the capability declarations every bubblewrap backend shares
    /// (`name`, `coding_cli_unsupported_reason`) without depending on whether
    /// `bwrap` is installed on the host asking. `is_available` still probes,
    /// so the answer stays honest; `with_roots` remains the only constructor
    /// that yields a backend bound to a policy's roots, which is what wrapping
    /// a command depends on.
    pub fn for_capability_checks() -> Self {
        Self {
            workspace_dir: None,
            allowed_roots: Vec::new(),
            allowed_roots_read_only: Vec::new(),
        }
    }

    /// Decide availability by entering the namespace execution will enter.
    /// The launcher's version is never asked: `bwrap --version` answers on
    /// hosts that forbid unprivileged user namespaces, and on those hosts
    /// every wrapped command then fails on `--unshare-all` — availability has
    /// to be decided by the same wrapping that execution depends on. A missing
    /// launcher is still reported as `NotFound`, from resolution rather than
    /// from a run.
    fn probe_namespace(&self) -> std::io::Result<()> {
        let launcher = Self::resolve_launcher()?;
        let support = Self::detect_hardening_support(&launcher);
        let probe_program = resolve_executable(OsStr::new("true")).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Bubblewrap namespace could not be probed: {error}"),
            )
        })?;

        let mut probe = Command::new(&probe_program);
        self.wrap_invocation(
            &mut probe,
            support,
            &launcher,
            &[OsString::from(probe_program.as_os_str())],
        )?;

        let output = probe.output().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Bubblewrap namespace could not be created: {error}"),
            )
        })?;
        if !output.status.success() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Bubblewrap cannot create a sandbox on this host: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }

        Ok(())
    }

    fn resolve_launcher() -> std::io::Result<PathBuf> {
        resolve_executable(OsStr::new("bwrap")).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("Bubblewrap launcher could not be resolved: {error}"),
            )
        })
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
        Self::for_capability_checks()
    }

    #[cfg(test)]
    fn for_test_with_roots(
        workspace_dir: Option<PathBuf>,
        allowed_roots: Vec<PathBuf>,
        allowed_roots_read_only: Vec<PathBuf>,
    ) -> Self {
        Self {
            workspace_dir,
            allowed_roots,
            allowed_roots_read_only,
        }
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
        self.wrap_invocation(cmd, support, launcher, &invocation)
    }

    /// bwrap applies mounts in argument order, so a mount at an ancestor path
    /// hides whatever is already mounted beneath it. Ordering every root
    /// parent-first leaves the most specific rule in force, whichever tier it
    /// came from: a read-only `/srv` no longer swallows a writable
    /// `/srv/agent/ws`, and a read-only `/srv/secret` still wins inside a
    /// writable `/srv`.
    ///
    /// An extra root that does not exist is skipped rather than bound, the way
    /// Landlock skips it. One stale entry in a shared policy must not make the
    /// whole namespace refuse to start and leave the daemon with no sandbox at
    /// all. The workspace is never skipped: a missing workspace is a failure
    /// worth hearing about.
    fn ordered_root_binds(&self) -> Vec<(&'static str, PathBuf)> {
        let mut binds: Vec<(&'static str, PathBuf)> = self
            .workspace_dir
            .iter()
            .map(|root| ("--bind", root.clone()))
            .chain(
                self.allowed_roots
                    .iter()
                    .filter(|root| Self::extra_root_exists(root))
                    .map(|root| ("--bind", root.clone())),
            )
            .chain(
                self.allowed_roots_read_only
                    .iter()
                    .filter(|root| !self.is_writable_root(root))
                    .filter(|root| Self::extra_root_exists(root))
                    .map(|root| ("--ro-bind", root.clone())),
            )
            .collect();
        binds.sort_by_key(|(_, root)| root.components().count());
        binds
    }

    /// A read-only entry that a write grant already covers is contradictory
    /// configuration, and ordering alone cannot settle it: equal depths keep
    /// their chain position, so the read-only entry would land last and mount
    /// the workspace read-only — every write then failing with EROFS and no
    /// explanation. The written grant wins, since the policy named it
    /// explicitly and the agent cannot work in a workspace it may not write.
    ///
    /// The same answer holds for a read-only entry NESTED in a writable root:
    /// `SecurityPolicy::is_resolved_path_allowed` authorizes a write anywhere
    /// under a write-capable tier, and the read-only tier never denies a
    /// write, so a nested `--ro-bind` would withhold what the policy grants.
    /// Leaving that root unbound keeps the writable parent's mount in force
    /// over it, which is the permission the policy resolves. A read-only root
    /// no write grant covers stays read-only, and a read-only ANCESTOR of a
    /// writable root stays read-only with the deeper writable bind winning
    /// inside it.
    fn is_writable_root(&self, root: &Path) -> bool {
        self.workspace_dir
            .iter()
            .chain(self.allowed_roots.iter())
            .any(|writable| root.starts_with(writable))
    }

    fn extra_root_exists(root: &Path) -> bool {
        if root.exists() {
            return true;
        }

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "backend": "bubblewrap",
                    "root": root.display().to_string(),
                })
            ),
            "bubblewrap skips an allowed root that does not exist"
        );
        false
    }

    fn wrap_invocation(
        &self,
        cmd: &mut Command,
        support: BubblewrapHardeningSupport,
        launcher: &Path,
        invocation: &[OsString],
    ) -> std::io::Result<()> {
        // Only a directory the caller has already chosen is selected, and it is
        // never replaced by a guess. bwrap keeps the inherited working
        // directory when that path exists inside the namespace and falls back
        // to `/` when it does not — measured on Astra 1.8.7 — so binding the
        // roots is what puts a command in the right place, including for a
        // caller that sets its directory after wrapping. Substituting the
        // workspace here would override such a caller's choice instead.
        let current_dir = cmd.get_current_dir().map(Path::to_path_buf);
        let mut bwrap_cmd = Command::new(launcher);
        bwrap_cmd.args([
            "--ro-bind",
            "/usr",
            "/usr",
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
        for system_path in SYSTEM_READ_ONLY_PATHS {
            if std::path::Path::new(system_path).exists() {
                bwrap_cmd.args(["--ro-bind", system_path, system_path]);
            }
        }
        for (flag, root) in self.ordered_root_binds() {
            bwrap_cmd.arg(flag).arg(&root).arg(&root);
        }

        // The caller's working directory is selected, never bound: binding it
        // would grant a root the policy never allowed. A directory outside the
        // bound roots therefore makes bubblewrap refuse out loud, instead of
        // leaving the command to run somewhere it did not ask for.
        //
        // Only the namespace's directory is selected. Setting the launcher's
        // own working directory too would resolve a relative path twice and
        // turn a directory the daemon cannot enter into an opaque spawn error
        // instead of bubblewrap's own diagnostic.
        if let Some(current_dir) = current_dir {
            bwrap_cmd.arg("--chdir").arg(&current_dir);
        }
        bwrap_cmd.args(invocation);

        *cmd = bwrap_cmd;
        Ok(())
    }
}

impl Sandbox for BubblewrapSandbox {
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
        self.probe_namespace().is_ok()
    }

    fn name(&self) -> &str {
        "bubblewrap"
    }

    fn description(&self) -> &str {
        "User namespace sandbox (requires bwrap)"
    }

    fn coding_cli_unsupported_reason(&self) -> Option<&'static str> {
        Some(
            "bubblewrap sandbox unshares the network, so a coding CLI cannot reach the model endpoint it drives",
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
        BubblewrapSandbox::for_test()
            .wrap_invocation(
                &mut cmd,
                BubblewrapHardeningSupport::default(),
                Path::new("/usr/bin/bwrap"),
                &invocation,
            )
            .unwrap();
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
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("bwrap");
        // Copy an existing binary from a child so this process never writes a
        // fresh executable, and `--version` still succeeds.
        let copied = Command::new("/bin/sh")
            .args(["-c", r#"cp "$1" "$2" && chmod 755 "$2""#, "sh"])
            .arg("/usr/bin/true")
            .arg(&launcher)
            .status()
            .unwrap();
        assert!(copied.success(), "copy bubblewrap launcher fixture");
        let launcher = launcher.canonicalize().unwrap();
        let sandbox = BubblewrapSandbox::for_test();
        // The fixture is never executed: a sibling test's spawn can inherit
        // this file's write handle across a fork, and exec then fails with
        // ETXTBSY until that child is gone. The claim under test is the
        // launcher's identity in the wrapped command, which needs no run at
        // all — `detect_hardening_support` is covered by its own test.
        let support = BubblewrapHardeningSupport::default();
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

        assert!(reason.contains("network"));
        assert!(reason.contains("model endpoint"));
    }

    /// The namespace carries system roots only, so a workspace that is not
    /// bound is simply absent inside: `pwd` answers `/` and the agent's own
    /// files are gone. Binding it is what makes the fallback usable at all,
    /// and it is also what lets bwrap keep an inherited working directory
    /// instead of dropping to `/`.
    ///
    /// No directory is selected for a command that has not chosen one: a
    /// caller that sets its working directory after wrapping would otherwise
    /// have that choice overridden by a `--chdir` it cannot undo.
    #[test]
    fn bubblewrap_binds_the_workspace_without_selecting_it_for_a_caller() {
        let workspace = PathBuf::from("/srv/agent/workspace");
        let sandbox =
            BubblewrapSandbox::for_test_with_roots(Some(workspace.clone()), Vec::new(), Vec::new());
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        let workspace = workspace.to_string_lossy().to_string();
        assert!(
            args.windows(3)
                .any(|window| window == ["--bind", &workspace, &workspace]),
            "the validated workspace must be bound read-write: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg == "--chdir"),
            "a command that chose no directory must not have one chosen for it: {args:?}"
        );
    }

    /// `allowed_roots` and `allowed_roots_read_only` are separate tiers in the
    /// policy, and the namespace has to keep them apart too.
    ///
    /// The roots are real directories: an extra root that does not exist is
    /// skipped on purpose, so paths invented for the test would measure the
    /// host's directory layout instead of the tiers.
    #[test]
    fn bubblewrap_binds_extra_roots_by_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let read_write = tmp.path().join("rw");
        let read_only = tmp.path().join("ro");
        std::fs::create_dir(&read_write).unwrap();
        std::fs::create_dir(&read_only).unwrap();
        let sandbox = BubblewrapSandbox::for_test_with_roots(
            None,
            vec![read_write.clone()],
            vec![read_only.clone()],
        );
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        let read_write = read_write.to_string_lossy().to_string();
        let read_only = read_only.to_string_lossy().to_string();
        assert!(
            args.windows(3)
                .any(|window| window == ["--bind", &read_write, &read_write]),
            "a read-write root must be bound read-write: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|window| window == ["--ro-bind", &read_only, &read_only]),
            "a read-only root must be bound read-only: {args:?}"
        );
        assert!(
            !args
                .windows(3)
                .any(|window| window == ["--bind", &read_only, &read_only]),
            "a read-only root must never be bound read-write: {args:?}"
        );
    }

    /// A read-only root nested in a writable one is not a narrower grant the
    /// namespace may enforce: the policy authorizes writes anywhere under a
    /// write-capable tier, so mounting the nested root read-only would fail
    /// writes the agent is allowed to make. The writable parent's mount stays
    /// in force over it, while a read-only root outside every write grant is
    /// still bound read-only.
    #[test]
    fn bubblewrap_keeps_a_writable_parent_over_a_nested_read_only_root() {
        let tmp = tempfile::tempdir().unwrap();
        let read_write = tmp.path().join("rw");
        let nested = read_write.join("helper");
        let unrelated = tmp.path().join("ro");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(&unrelated).unwrap();
        let sandbox = BubblewrapSandbox::for_test_with_roots(
            None,
            vec![read_write.clone()],
            vec![nested.clone(), unrelated.clone()],
        );
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        let read_write = read_write.to_string_lossy().to_string();
        let nested = nested.to_string_lossy().to_string();
        let unrelated = unrelated.to_string_lossy().to_string();
        assert!(
            args.windows(3)
                .any(|window| window == ["--bind", &read_write, &read_write]),
            "the writable parent must still be bound read-write: {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg == &nested),
            "a read-only root inside a writable one must not be bound at all: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|window| window == ["--ro-bind", &unrelated, &unrelated]),
            "a read-only root outside every write grant stays read-only: {args:?}"
        );
    }

    /// Every bubblewrap bind grants read access, so a write-only root cannot
    /// be honoured. Binding it read-write would hand out the read access the
    /// policy withheld, so the configuration is refused and auto-selection is
    /// told why.
    #[test]
    fn bubblewrap_refuses_write_only_roots() {
        let error = BubblewrapSandbox::with_roots(
            None,
            Vec::new(),
            Vec::new(),
            vec![PathBuf::from("/srv/shared/wo")],
        )
        .expect_err("write-only roots have no bubblewrap translation");

        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(
            error.to_string().contains("allowed_roots_write_only"),
            "the refusal must name the tier it cannot express: {error}"
        );
    }

    /// Replacing the command must not lose the directory it was told to run
    /// in — firejail keeps that guarantee next door by restoring the host-side
    /// working directory. Bubblewrap keeps it by selecting the directory
    /// inside the namespace instead, and deliberately leaves the launcher's
    /// own working directory alone: setting both would resolve a relative path
    /// twice and bury bubblewrap's diagnostic under a spawn error.
    #[test]
    fn bubblewrap_wrap_command_selects_the_callers_directory_inside_the_namespace() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        let sandbox = BubblewrapSandbox::for_test_with_roots(
            Some(workspace),
            vec![elsewhere.clone()],
            vec![],
        );
        let mut cmd = Command::new("echo");
        cmd.current_dir(&elsewhere).arg("test");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        assert_eq!(
            cmd.get_current_dir(),
            None,
            "the launcher's own working directory must be left alone"
        );
        let elsewhere = elsewhere.to_string_lossy().to_string();
        assert!(
            args(&cmd)
                .windows(2)
                .any(|window| window == ["--chdir", &elsewhere]),
            "the caller's working directory must be selected inside the namespace"
        );
    }

    /// `/etc` as a whole carries every service's credentials, including the
    /// private keys Landlock refuses to cover. Only the named entries may be
    /// bound.
    #[test]
    fn bubblewrap_binds_named_system_files_but_never_all_of_etc() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        assert!(
            !args
                .windows(3)
                .any(|window| window == ["--ro-bind", "/etc", "/etc"]),
            "the whole of /etc must never be bound: {args:?}"
        );
        assert!(
            !SYSTEM_READ_ONLY_PATHS.contains(&"/etc"),
            "the whole of /etc must never be a system path"
        );
        if Path::new("/etc/passwd").exists() {
            assert!(
                args.windows(3)
                    .any(|window| window == ["--ro-bind", "/etc/passwd", "/etc/passwd"]),
                "account lookup must still work inside the namespace: {args:?}"
            );
        }
    }

    /// Availability is decided by building this very bind set, so a path that
    /// does not exist must never appear in it: `bwrap` would die on "Can't
    /// find source path" and the backend would report itself unavailable on a
    /// host where it works fine.
    #[cfg(target_os = "linux")]
    #[test]
    fn bubblewrap_binds_nothing_that_does_not_exist() {
        let sandbox = BubblewrapSandbox::for_test();
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        for window in args.windows(3) {
            if window[0] == "--ro-bind" || window[0] == "--bind" {
                assert!(
                    Path::new(&window[1]).exists(),
                    "{} is bound but does not exist: {args:?}",
                    window[1]
                );
            }
        }
    }

    /// A path named by both tiers is contradictory configuration. Ordering
    /// cannot settle it, since equal depths keep their chain position and the
    /// read-only entry would land last and mount the workspace read-only.
    #[test]
    fn bubblewrap_keeps_a_root_named_by_both_tiers_writable() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().to_path_buf();
        let sandbox = BubblewrapSandbox::for_test_with_roots(
            Some(shared.clone()),
            Vec::new(),
            vec![shared.clone()],
        );
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        let shared = shared.to_string_lossy().to_string();
        assert!(
            !args
                .windows(3)
                .any(|window| window == ["--ro-bind", &shared, &shared]),
            "the workspace must not also be bound read-only: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|window| window == ["--bind", &shared, &shared]),
            "the written grant must survive: {args:?}"
        );
    }

    fn bind_position(args: &[String], flag: &str, path: &Path) -> usize {
        let path = path.to_string_lossy().to_string();
        args.windows(3)
            .position(|window| window == [flag, &path, &path])
            .unwrap_or_else(|| panic!("{flag} {path} is missing from {args:?}"))
    }

    /// bwrap applies mounts in argument order, so a read-only ancestor listed
    /// after the workspace mounts over it and leaves the agent's own directory
    /// read-only. "Read the tree, write the workspace" is exactly that shape,
    /// and every write would fail with EROFS and no explanation.
    #[test]
    fn bubblewrap_binds_roots_parent_first() {
        let tmp = tempfile::tempdir().unwrap();
        let read_only_ancestor = tmp.path().to_path_buf();
        let workspace = read_only_ancestor.join("agent/ws");
        let sandbox = BubblewrapSandbox::for_test_with_roots(
            Some(workspace.clone()),
            Vec::new(),
            vec![read_only_ancestor.clone()],
        );
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        assert!(
            bind_position(&args, "--ro-bind", &read_only_ancestor)
                < bind_position(&args, "--bind", &workspace),
            "the read-only ancestor must be bound before the workspace it contains: {args:?}"
        );
    }

    /// One stale entry in a shared policy must not make the whole namespace
    /// refuse to start, which would leave `auto` with no sandbox at all on the
    /// very hosts this backend exists for. Landlock skips an absent root the
    /// same way.
    #[test]
    fn bubblewrap_skips_an_allowed_root_that_does_not_exist() {
        let present = tempfile::tempdir().unwrap();
        let absent = present.path().join("gone");
        let sandbox = BubblewrapSandbox::for_test_with_roots(
            None,
            vec![present.path().to_path_buf(), absent.clone()],
            Vec::new(),
        );
        let mut cmd = Command::new("echo");
        sandbox
            .wrap_command_with_support(&mut cmd, BubblewrapHardeningSupport::default())
            .unwrap();

        let args = args(&cmd);
        let absent = absent.to_string_lossy().to_string();
        assert!(
            !args.iter().any(|arg| arg == &absent),
            "an absent allowed root must not be bound: {args:?}"
        );
        // Panics with the full argument list if the surviving root was dropped
        // along with the absent one.
        bind_position(&args, "--bind", present.path());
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

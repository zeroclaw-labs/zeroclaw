//! macOS sandbox-exec (Seatbelt) sandbox backend.

use crate::security::traits::Sandbox;
use std::collections::{BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub(super) const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

#[derive(Debug, Clone)]
pub struct SeatbeltSandbox {
    /// Directory where per-session policy files are stored.
    policy_dir: PathBuf,
    /// Path to the generated policy file for this session.
    policy_path: PathBuf,
}

impl SeatbeltSandbox {
    /// Create a new Seatbelt sandbox, generating a per-session policy file.
    /// Returns an error if `sandbox-exec` is not available or the policy file
    /// cannot be written.
    pub fn new() -> std::io::Result<Self> {
        Self::with_workspace(None)
    }

    /// Create a new Seatbelt sandbox for the provided workspace root.
    /// If no workspace is provided, falls back to the process current
    /// directory for compatibility with direct construction.
    pub fn with_workspace(workspace: Option<&Path>) -> std::io::Result<Self> {
        Self::with_roots(workspace, &[], &[], &[], &[])
    }

    /// Create a new Seatbelt sandbox for the provided workspace root plus the
    /// extra filesystem roots resolved from `SecurityPolicy` (carried in
    /// `SandboxExtraRoots`).
    ///
    /// Tier semantics mirror the Landlock backend:
    /// - `read_write` roots receive `file-read*` and `file-write*` grants;
    /// - `read_only` roots receive `file-read*` grants only;
    /// - `write_only` roots receive `file-write*` grants only.
    ///
    /// Seatbelt is defense in depth: this grants nothing beyond the tiers the
    /// application layer already resolved, and every path is interpolated
    /// through the Seatbelt string-literal escaping seam so a configured root
    /// cannot break out of its SBPL string literal.
    /// Existing symlinks are resolved before granting or restricting access;
    /// missing descendants are retained, but resolution errors are returned.
    pub fn with_roots(
        workspace: Option<&Path>,
        read_write: &[PathBuf],
        read_only: &[PathBuf],
        write_only: &[PathBuf],
        forbidden: &[PathBuf],
    ) -> std::io::Result<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::with_roots_for_home(
            workspace,
            read_write,
            read_only,
            write_only,
            forbidden,
            home.as_deref(),
        )
    }

    /// [`Self::with_roots`] with an explicit account home, so the home-dotfile
    /// grant does not depend on reading process-global `$HOME`.
    fn with_roots_for_home(
        workspace: Option<&Path>,
        read_write: &[PathBuf],
        read_only: &[PathBuf],
        write_only: &[PathBuf],
        forbidden: &[PathBuf],
        home: Option<&Path>,
    ) -> std::io::Result<Self> {
        if !Self::is_installed() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "sandbox-exec not found (requires macOS)",
            ));
        }

        let workspace = match workspace {
            Some(path) => path.to_path_buf(),
            None => std::env::current_dir()?,
        };
        let mut symlinks = BTreeSet::new();
        let workspace = resolve_policy_root(&workspace, &mut symlinks)?;
        let mut resolve_roots = |roots: &[PathBuf]| {
            roots
                .iter()
                .map(|root| resolve_policy_root(root, &mut symlinks))
                .collect::<std::io::Result<Vec<_>>>()
        };
        let read_write = resolve_roots(read_write)?;
        let read_only = resolve_roots(read_only)?;
        let write_only = resolve_roots(write_only)?;
        let configured_forbidden = forbidden
            .iter()
            .map(|path| configured_location(path))
            .collect::<std::io::Result<Vec<_>>>()?;
        let resolved_forbidden = resolve_roots(forbidden)?;
        let configured_home = home
            .filter(|home| home.is_absolute())
            .map(Path::to_path_buf);
        let home = configured_home
            .as_deref()
            .map(|home| resolve_policy_root(home, &mut symlinks))
            .transpose()?;
        let mut forbidden = retain_configured_forbidden_locations(
            &configured_forbidden,
            resolved_forbidden,
            configured_home.as_deref(),
            home.as_deref(),
        );
        if let Some(home) = home.as_deref() {
            for name in HOME_DOTFILE_CREDENTIALS {
                forbidden.push(resolve_policy_root(&home.join(name), &mut symlinks)?);
            }
        }
        let mut policy = generate_policy_for_home(
            &workspace,
            &read_write,
            &read_only,
            &write_only,
            &forbidden,
            home.as_deref(),
        );
        // Traversal must survive tier denials, without granting the contents of
        // a regular file that replaces a configured symlink after construction.
        policy.push_str(&ancestor_metadata_rules(
            symlinks.iter().map(PathBuf::as_path),
        ));
        for symlink in &symlinks {
            let literal = seatbelt_string_literal(&symlink.to_string_lossy());
            policy.push_str(&format!(
                "(allow file-read-metadata (require-all (literal \"{literal}\") (vnode-type SYMLINK)))\n"
            ));
        }

        let policy_dir = std::env::temp_dir().join("zeroclaw-seatbelt");
        std::fs::create_dir_all(&policy_dir)?;
        let session_id = uuid::Uuid::new_v4();
        let policy_path = policy_dir.join(format!("{session_id}.sb"));
        std::fs::write(&policy_path, &policy)?;

        Ok(Self {
            policy_dir,
            policy_path,
        })
    }

    /// Probe if sandbox-exec is available (for auto-detection).
    pub fn probe() -> std::io::Result<Self> {
        Self::new()
    }

    /// Check if `sandbox-exec` is available on this system.
    fn is_installed() -> bool {
        Path::new(SANDBOX_EXEC_PATH).is_file()
    }

    /// Return the path to the generated policy file.
    pub fn policy_path(&self) -> &Path {
        &self.policy_path
    }

    /// Return the policy directory path.
    pub fn policy_dir(&self) -> &Path {
        &self.policy_dir
    }
}

impl Drop for SeatbeltSandbox {
    fn drop(&mut self) {
        // Clean up the per-session policy file
        let _ = std::fs::remove_file(&self.policy_path);
    }
}

impl SeatbeltSandbox {
    fn wrap_invocation(&self, cmd: &mut Command, invocation: &[OsString]) -> std::io::Result<()> {
        let current_dir = cmd.get_current_dir().map(Path::to_path_buf);

        // Use the same fixed system binary checked by availability detection.
        // Resolving a bare name through PATH would happen before Seatbelt is
        // active and could select an attacker-controlled workspace executable.
        let mut sandbox_cmd = Command::new(SANDBOX_EXEC_PATH);
        sandbox_cmd.arg("-f");
        sandbox_cmd.arg(&self.policy_path);
        sandbox_cmd.args(invocation);
        if let Some(current_dir) = current_dir {
            sandbox_cmd.current_dir(current_dir);
        }

        *cmd = sandbox_cmd;
        Ok(())
    }
}

impl Sandbox for SeatbeltSandbox {
    fn wrap_command(&self, cmd: &mut Command) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, None)?;
        self.wrap_invocation(cmd, &invocation)
    }

    fn wrap_shell_command(
        &self,
        cmd: &mut Command,
        shell_program: Option<&OsStr>,
    ) -> std::io::Result<()> {
        let invocation = super::shell_identity::invocation(cmd, shell_program)?;
        self.wrap_invocation(cmd, &invocation)
    }

    fn is_available(&self) -> bool {
        Self::is_installed() && self.policy_path.exists()
    }

    fn name(&self) -> &str {
        "sandbox-exec"
    }

    fn description(&self) -> &str {
        "macOS Seatbelt sandbox (built-in sandbox-exec)"
    }
}

/// Absolute form of a configured root without following its final symlink.
fn configured_location(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Keep each configured forbidden spelling alongside its resolved target so a
/// later replacement of a hidden alias remains denied. When HOME itself is an
/// alias, also map the configured relative name onto the resolved HOME.
fn retain_configured_forbidden_locations(
    configured: &[PathBuf],
    resolved: Vec<PathBuf>,
    configured_home: Option<&Path>,
    resolved_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = resolved;
    let mut push_unique = |path: PathBuf| {
        if !out.iter().any(|existing| existing == &path) {
            out.push(path);
        }
    };
    for path in configured {
        push_unique(path.clone());
        if let (Some(configured_home), Some(resolved_home)) = (configured_home, resolved_home)
            && configured_home != resolved_home
            && let Ok(rel) = path.strip_prefix(configured_home)
        {
            push_unique(resolved_home.join(rel));
        }
    }
    out
}

/// Resolve existing symlinks while retaining absent suffixes for future writes.
fn resolve_policy_root(path: &Path, symlinks: &mut BTreeSet<PathBuf>) -> std::io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut pending: VecDeque<_> = absolute
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    let mut resolved = PathBuf::new();
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        match Path::new(&part).components().next() {
            Some(Component::RootDir) => resolved.push(Path::new("/")),
            Some(Component::CurDir) => {}
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(Component::Normal(_)) => {
                let next = resolved.join(&part);
                match next.symlink_metadata() {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        hops += 1;
                        if hops > 64 {
                            return Err(std::io::Error::other(
                                "Seatbelt root symlink limit exceeded",
                            ));
                        }
                        let target = std::fs::read_link(&next)?;
                        symlinks.insert(next);
                        for component in target.components().rev() {
                            pending.push_front(component.as_os_str().to_owned());
                        }
                    }
                    Ok(_) => resolved = next.canonicalize()?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => resolved = next,
                    Err(error) => return Err(error),
                }
            }
            _ => return Err(std::io::Error::other("Invalid Seatbelt root component")),
        }
    }
    Ok(resolved)
}

fn seatbelt_string_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str(r"\\"),
            '"' => escaped.push_str(r#"\""#),
            '\n' => escaped.push_str(r"\n"),
            '\r' => escaped.push_str(r"\r"),
            '\t' => escaped.push_str(r"\t"),
            c if c.is_control() => escaped.push('?'),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Build one `(<decision> <filter> (subpath "<root>"))` rule per root, routing
/// every path through the Seatbelt string-literal escaping seam.
fn subpath_rules(decision: &str, filter: &str, roots: &[PathBuf]) -> String {
    let mut rules = String::new();
    for root in roots {
        let literal = seatbelt_string_literal(&root.to_string_lossy());
        rules.push_str(&format!("({decision} {filter} (subpath \"{literal}\"))\n"));
    }
    rules
}

fn ancestor_metadata_rules<'a>(roots: impl IntoIterator<Item = &'a Path>) -> String {
    let mut ancestors = std::collections::BTreeSet::new();
    for root in roots {
        for ancestor in root.ancestors().skip(1) {
            if ancestor != Path::new("/") {
                ancestors.insert(ancestor.to_path_buf());
            }
        }
    }

    let mut rules = String::new();
    for ancestor in ancestors {
        let literal = seatbelt_string_literal(&ancestor.to_string_lossy());
        rules.push_str(&format!(
            "(allow file-read-metadata (literal \"{literal}\"))\n"
        ));
    }
    rules
}

/// Home-relative dotfiles a sandboxed command may read so the toolchains it
/// builds with can load their own configuration. Deliberately narrow: every
/// other path under the home, including the ZeroClaw install directory
/// (`~/.zeroclaw`, which holds the provider keys and the secret-store key) and
/// credential stores such as `~/.docker`, `~/.kube`, `~/.npmrc`, `~/.pypirc`,
/// `~/.password-store` and the shell histories, stays closed by
/// `(deny default)` unless the operator grants it explicitly.
const HOME_DOTFILE_ALLOWLIST: &[&str] = &[".cargo", ".rustup", ".nvm", ".gitconfig"];

/// Files inside an allowlisted dotfile that hold credentials rather than
/// toolchain configuration.
const HOME_DOTFILE_CREDENTIALS: &[&str] = &[".cargo/credentials", ".cargo/credentials.toml"];

fn path_has_hidden_component(path: &Path) -> bool {
    path.components().any(|component| match component {
        std::path::Component::Normal(name) => name.to_string_lossy().starts_with('.'),
        _ => false,
    })
}

/// Read grant for the allowlisted home dotfiles (tool configs such as
/// `~/.cargo` or `~/.gitconfig`), followed by deny rules for the credential
/// paths that grant would otherwise open. Seatbelt last-match wins, so the
/// denies follow the allows. Only the given home is granted; other accounts'
/// homes stay closed. Returns an empty string when no absolute home is known
/// (no `/Users/[^/]+` fallback).
///
/// Every grant is a `subpath` filter on one allowlisted entry instead of a
/// single `<home>/.` prefix, so the home goes through the same string-literal
/// escaping seam as every other path and cannot break out of its literal, and
/// a newly added dotfile directory cannot become readable by accident.
fn home_dotfile_rules(home: Option<&Path>, forbidden: &[PathBuf]) -> String {
    let Some(home) = home.filter(|home| home.is_absolute()) else {
        return String::new();
    };

    // A forbidden path equal to HOME, or an ancestor of HOME, would otherwise
    // lose to this more-specific `HOME/.` convenience grant under the
    // canonical depth rule. Skip the grant entirely in that case; explicit
    // allowed_roots still arrive through the extra-root path.
    for path in forbidden {
        if path == home || home.starts_with(path) {
            return String::new();
        }
    }

    let mut rules = String::from(
        "\n;; Allow reading the home dotfiles of the toolchains sandboxed commands use\n",
    );
    for name in HOME_DOTFILE_ALLOWLIST {
        let literal = seatbelt_string_literal(&home.join(name).to_string_lossy());
        rules.push_str(&format!("(allow file-read* (subpath \"{literal}\"))\n"));
    }
    let mut denied = BTreeSet::new();
    for name in HOME_DOTFILE_CREDENTIALS {
        denied.insert(home.join(name));
    }
    // Resolved forbidden paths whose first home-relative component is a
    // dotfile/dir would otherwise ride the Seatbelt `HOME/.` string prefix.
    // Path::starts_with("/home/.") does not match "/home/.private" because
    // "." and ".private" are distinct components, so compare components.
    for path in forbidden {
        match path.strip_prefix(home) {
            Ok(rel) => {
                let Some(std::path::Component::Normal(name)) = rel.components().next() else {
                    continue;
                };
                if name.to_string_lossy().starts_with('.') {
                    denied.insert(path.to_path_buf());
                }
            }
            Err(_) => {
                // Configured spelling under an unresolved HOME alias must stay
                // denied after that name is replaced with a regular file.
                if path_has_hidden_component(path) {
                    denied.insert(path.to_path_buf());
                }
            }
        }
    }
    for path in denied {
        let literal = seatbelt_string_literal(&path.to_string_lossy());
        rules.push_str(&format!("(deny file-read* (subpath \"{literal}\"))\n"));
        rules.push_str(&format!("(deny file-write* (subpath \"{literal}\"))\n"));
    }
    rules
}

#[cfg(test)]
fn generate_policy(
    workspace: &Path,
    read_write: &[PathBuf],
    read_only: &[PathBuf],
    write_only: &[PathBuf],
) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    generate_policy_for_home(
        workspace,
        read_write,
        read_only,
        write_only,
        &[],
        home.as_deref(),
    )
}

fn generate_policy_for_home(
    workspace: &Path,
    read_write: &[PathBuf],
    read_only: &[PathBuf],
    write_only: &[PathBuf],
    forbidden: &[PathBuf],
    home: Option<&Path>,
) -> String {
    let workspace_str = seatbelt_string_literal(&workspace.to_string_lossy());
    let root_ancestor_rules = ancestor_metadata_rules(
        std::iter::once(workspace)
            .chain(read_write.iter().map(PathBuf::as_path))
            .chain(read_only.iter().map(PathBuf::as_path))
            .chain(write_only.iter().map(PathBuf::as_path)),
    );
    let mut extra_root_restrictions = String::new();
    extra_root_restrictions.push_str(&subpath_rules("deny", "file-write*", read_only));
    extra_root_restrictions.push_str(&subpath_rules("deny", "file-read*", write_only));

    // Seatbelt uses the last matching rule. Put policy-derived grants after the
    // restrictions so workspace and overlapping configured tiers retain the
    // union of rights authorized by SecurityPolicy.
    let mut policy_root_grants = String::new();
    policy_root_grants.push_str(&format!(
        "(allow file-read* (subpath \"{workspace_str}\"))\n"
    ));
    policy_root_grants.push_str(&format!(
        "(allow file-write* (subpath \"{workspace_str}\"))\n"
    ));
    policy_root_grants.push_str(&subpath_rules("allow", "file-read*", read_write));
    policy_root_grants.push_str(&subpath_rules("allow", "file-write*", read_write));
    policy_root_grants.push_str(&subpath_rules("allow", "file-read*", read_only));
    policy_root_grants.push_str(&subpath_rules("allow", "file-write*", write_only));
    format!(
        r#"(version 1)

;; Deny everything by default
(deny default)

;; ── Process execution ──────────────────────────────────────
;; Allow basic process operations needed for command execution
(allow process-exec)
(allow process-fork)
(allow signal (target self))

;; ── Filesystem reads ───────────────────────────────────────
;; Allow reading system libraries, frameworks, and executables
(allow file-read*
    (subpath "/usr")
    (subpath "/bin")
    (subpath "/sbin")
    (subpath "/Library")
    (subpath "/System")
    (subpath "/private/var")
    (subpath "/dev")
    (subpath "/etc")
    (subpath "/Applications")
    (subpath "/opt")
    (subpath "/nix")
    (literal "/")
    (subpath "/var"))

;; Allow reading the workspace
(allow file-read* (subpath "{workspace}"))

;; Allow reading temp directories (needed for policy file itself)
(allow file-read* (subpath "/tmp"))
(allow file-read* (subpath "/private/tmp"))
(allow file-read*
    (regex #"^/private/var/folders/"))

{home_dotfile_rules}

;; ── Filesystem writes ──────────────────────────────────────
;; Only allow writes to workspace and temp directories
(allow file-write*
    (subpath "{workspace}"))
(allow file-write*
    (subpath "/tmp")
    (subpath "/private/tmp"))
(allow file-write*
    (regex #"^/private/var/folders/"))
(allow file-write* (subpath "/dev/null"))
(allow file-write* (subpath "/dev/tty"))

;; ── Configured extra roots ─────────────────────────────────
;; Tiered grants mirroring SecurityPolicy's resolved allowed-roots tiers:
;; read-write roots receive file-read* and file-write*, read-only roots
;; file-read* only, and write-only roots file-write* only. Seatbelt is
;; defense in depth: no root outside the resolved tiers is granted here.
;; Literal metadata grants on root ancestors permit path traversal and Git
;; canonicalization without exposing ancestor directory contents.
{root_ancestor_rules}
;; Restrictions come after the broad compatibility grants above. Policy-owned
;; workspace and tier grants follow them so overlapping policy roots compose.
{extra_root_restrictions}{policy_root_grants}

;; ── Network ────────────────────────────────────────────────
;; Deny all network by default (inherited from deny default)
;; Allow DNS resolution only
(allow network-outbound
    (remote unix-socket (path-literal "/var/run/mDNSResponder")))
(allow system-socket)

;; Allow localhost connections only (for local dev servers).
;; Note: macOS sandbox-exec only accepts "localhost:*" or "*:port" in
;; (remote ip ...) filters — raw IP addresses cause the entire policy
;; to fail to parse.
(allow network-outbound
    (remote ip "localhost:*"))

;; ── Mach / IPC ─────────────────────────────────────────────
;; Allow basic mach services needed for process execution
(allow mach-lookup
    (global-name "com.apple.system.logger")
    (global-name "com.apple.system.notification_center")
    (global-name "com.apple.SecurityServer")
    (global-name "com.apple.CoreServices.coreservicesd"))

;; ── Sysctl / misc ──────────────────────────────────────────
(allow sysctl-read)
(allow mach-task-name)
"#,
        workspace = workspace_str,
        home_dotfile_rules = home_dotfile_rules(home, forbidden),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn seatbelt_shell_identity_survives_replacing_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = SeatbeltSandbox {
            policy_dir: dir.path().to_path_buf(),
            policy_path: dir.path().join("test.sb"),
        };
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["-c", "printf '%s' \"$0\""])
            .current_dir(dir.path());
        let invocation =
            crate::security::shell_identity::invocation(&cmd, Some(OsStr::new("sh"))).unwrap();
        sandbox.wrap_invocation(&mut cmd, &invocation).unwrap();
        assert_eq!(cmd.get_program(), SANDBOX_EXEC_PATH);
        assert!(
            cmd.get_args().collect::<Vec<_>>().ends_with(
                &invocation
                    .iter()
                    .map(OsString::as_os_str)
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
    }

    #[test]
    fn seatbelt_shell_identity_executes_without_gnu_env() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }

        let workspace = tempfile::tempdir().unwrap();
        let sandbox = SeatbeltSandbox::with_workspace(Some(workspace.path())).unwrap();
        let mut identity_cmd = Command::new("/bin/sh");
        identity_cmd
            .args(["-c", "printf '%s' \"$0\""])
            .current_dir(workspace.path());
        sandbox
            .wrap_shell_command(&mut identity_cmd, Some(OsStr::new("sh")))
            .unwrap();
        let output = identity_cmd.output().unwrap();
        assert!(
            output.status.success(),
            "sandboxed shell failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"sh");

        let payload = OsString::from_vec(b"quotes ' \" ; $() \xff".to_vec());
        let mut payload_cmd = Command::new("/bin/sh");
        payload_cmd
            .args(["-c", "printf '%s\\0' \"$1\"", "unused-$0"])
            .arg(&payload)
            .current_dir(workspace.path());
        sandbox
            .wrap_shell_command(&mut payload_cmd, Some(OsStr::new("sh")))
            .unwrap();
        let output = payload_cmd.output().unwrap();
        assert!(
            output.status.success(),
            "sandboxed shell payload failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut expected = payload.as_encoded_bytes().to_vec();
        expected.push(0);
        assert_eq!(output.stdout, expected);
    }

    /// RAII fixture directory under the user's home directory.
    ///
    /// Deliberately NOT under the policy's broad `/tmp`, `/private/tmp`,
    /// `/private/var/folders`, system, or hidden-dotfile (`$HOME/.` prefix)
    /// grants: a fixture the baseline policy can already touch would make the
    /// negative sibling assertions vacuous.
    struct HomeFixture {
        path: PathBuf,
    }

    impl HomeFixture {
        fn new(label: &str) -> Self {
            let home = std::env::var("HOME")
                .map(PathBuf::from)
                .expect("$HOME must be set for seatbelt integration fixtures");
            let path = home.join(format!(
                "zeroclaw-seatbelt-it-{}-{label}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).expect("failed to create fixture directory under $HOME");
            Self { path }
        }

        fn child(&self, name: &str) -> PathBuf {
            let path = self.path.join(name);
            std::fs::create_dir_all(&path).expect("failed to create fixture child directory");
            path
        }
    }

    impl Drop for HomeFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Run `sh -c <script>` with `$0` bound to `path` inside `sandbox`'s policy.
    fn sandboxed_sh(
        sandbox: &SeatbeltSandbox,
        cwd: &Path,
        script: &str,
        path: &Path,
    ) -> std::process::Output {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd.arg(path);
        cmd.current_dir(cwd);
        sandbox.wrap_command(&mut cmd).expect("wrap_command failed");
        cmd.output().expect("failed to spawn sandboxed command")
    }

    #[test]
    fn seatbelt_sandbox_name() {
        let sandbox = SeatbeltSandbox {
            policy_dir: PathBuf::from("/tmp/test-seatbelt"),
            policy_path: PathBuf::from("/tmp/test-seatbelt/test.sb"),
        };
        assert_eq!(sandbox.name(), "sandbox-exec");
    }

    #[test]
    fn seatbelt_description_mentions_macos() {
        let sandbox = SeatbeltSandbox {
            policy_dir: PathBuf::from("/tmp/test-seatbelt"),
            policy_path: PathBuf::from("/tmp/test-seatbelt/test.sb"),
        };
        assert!(sandbox.description().contains("macOS"));
        assert!(sandbox.description().contains("Seatbelt"));
    }

    #[test]
    fn generate_policy_contains_workspace_path() {
        let workspace = PathBuf::from("/Users/test/project");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.contains("/Users/test/project"));
    }

    #[test]
    fn generate_policy_escapes_workspace_path_string_literal() {
        let workspace = PathBuf::from("/tmp/zc\"quote\\slash\nnewline");
        let policy = generate_policy(&workspace, &[], &[], &[]);

        assert!(policy.contains(r#"(subpath "/tmp/zc\"quote\\slash\nnewline")"#));
        assert!(!policy.contains("zc\"quote\\slash\nnewline"));
    }

    #[test]
    fn generate_policy_uses_provided_workspace_for_access_rules() {
        let workspace = PathBuf::from("/tmp/zeroclaw-seatbelt-test-workspace");
        let policy = generate_policy(&workspace, &[], &[], &[]);

        assert!(
            policy.contains(
                r#"(allow file-read* (subpath "/tmp/zeroclaw-seatbelt-test-workspace"))"#
            )
        );
        assert!(policy.contains(r#"(subpath "/tmp/zeroclaw-seatbelt-test-workspace")"#));
    }

    #[test]
    fn generate_policy_denies_by_default() {
        let workspace = PathBuf::from("/tmp/workspace");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.contains("(deny default)"));
    }

    #[test]
    fn generate_policy_allows_workspace_writes() {
        let workspace = PathBuf::from("/home/user/code");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.contains("(allow file-write*"));
        assert!(policy.contains("/home/user/code"));
    }

    #[test]
    fn generate_policy_restricts_network() {
        let workspace = PathBuf::from("/tmp/workspace");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.contains("localhost"));
        assert!(!policy.contains("127.0.0.1"));
        assert!(!policy.contains("(allow network*)"));
    }

    #[test]
    fn generate_policy_allows_system_reads() {
        let workspace = PathBuf::from("/tmp/workspace");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.contains("(subpath \"/usr\")"));
        assert!(policy.contains("(subpath \"/bin\")"));
        assert!(policy.contains("(subpath \"/System\")"));
    }

    #[test]
    fn generate_policy_home_dotfile_grant_covers_only_the_allowlist() {
        let home = Path::new("/Users/alice.smith");
        let policy =
            generate_policy_for_home(&PathBuf::from("/tmp/test"), &[], &[], &[], &[], Some(home));
        for name in HOME_DOTFILE_ALLOWLIST {
            let path = format!("/Users/alice.smith/{name}");
            assert!(
                policy.contains(&format!(r#"(allow file-read* (subpath "{path}"))"#)),
                "toolchain dotfile {path} must stay readable; policy={policy}"
            );
        }
        assert!(
            !policy.contains("(prefix \""),
            "no blanket home-dotfile prefix grant; policy={policy}"
        );
        assert!(
            !policy.contains("/Users/[^/]+/\\."),
            "must not grant every account's home via /Users/[^/]+; policy={policy}"
        );
        // Every dotfile outside the allowlist is closed by `(deny default)` and
        // must not be named as a grant: the ZeroClaw install directory holds
        // provider keys and the secret-store key.
        for name in [
            ".zeroclaw",
            ".docker",
            ".kube",
            ".npmrc",
            ".pypirc",
            ".password-store",
            ".zsh_history",
        ] {
            let path = format!("/Users/alice.smith/{name}");
            assert!(
                !policy.contains(&format!(r#"(allow file-read* (subpath "{path}"))"#)),
                "{path} must not be granted; policy={policy}"
            );
        }
    }

    #[test]
    fn generate_policy_home_dotfile_denies_credentials_inside_the_allowlist() {
        let home = Path::new("/Users/alice");
        let policy =
            generate_policy_for_home(&PathBuf::from("/tmp/test"), &[], &[], &[], &[], Some(home));
        for name in HOME_DOTFILE_CREDENTIALS {
            let path = format!("/Users/alice/{name}");
            assert!(
                policy.contains(&format!(r#"(deny file-read* (subpath "{path}"))"#)),
                "must deny reads of {path}; policy={policy}"
            );
            assert!(
                policy.contains(&format!(r#"(deny file-write* (subpath "{path}"))"#)),
                "must deny writes of {path}; policy={policy}"
            );
        }
        let grant = policy
            .find(r#"(allow file-read* (subpath "/Users/alice/.cargo"))"#)
            .unwrap();
        let deny = policy
            .find(r#"(deny file-read* (subpath "/Users/alice/.cargo/credentials"))"#)
            .unwrap();
        assert!(
            grant < deny,
            "credential denies must follow the grant (last match wins)"
        );
    }

    #[test]
    fn generate_policy_home_dotfile_grant_honours_configured_forbidden_paths() {
        let home = Path::new("/Users/alice");
        let forbidden = vec![PathBuf::from("/Users/alice/.private-secrets")];
        let policy = generate_policy_for_home(
            &PathBuf::from("/tmp/test"),
            &[],
            &[],
            &[],
            &forbidden,
            Some(home),
        );
        assert!(
            policy.contains(r#"(allow file-read* (subpath "/Users/alice/.cargo"))"#),
            "toolchain grant must remain; policy={policy}"
        );
        assert!(
            policy.contains(r#"(deny file-read* (subpath "/Users/alice/.private-secrets"))"#),
            "configured forbidden path must be denied; policy={policy}"
        );
        assert!(
            policy.contains(r#"(deny file-write* (subpath "/Users/alice/.private-secrets"))"#),
            "configured forbidden path must deny writes; policy={policy}"
        );
        let grant = policy
            .find(r#"(allow file-read* (subpath "/Users/alice/.cargo"))"#)
            .unwrap();
        let deny = policy
            .find(r#"(deny file-read* (subpath "/Users/alice/.private-secrets"))"#)
            .unwrap();
        assert!(grant < deny, "configured deny must follow the grant");
    }

    #[test]
    fn retain_configured_forbidden_keeps_name_target_and_resolved_home_mapping() {
        let configured = vec![PathBuf::from("/alias/.private-secrets")];
        let resolved = vec![PathBuf::from("/real/.cargo/secrets")];
        let out = retain_configured_forbidden_locations(
            &configured,
            resolved,
            Some(Path::new("/alias")),
            Some(Path::new("/real")),
        );
        assert!(out.contains(&PathBuf::from("/alias/.private-secrets")));
        assert!(out.contains(&PathBuf::from("/real/.cargo/secrets")));
        assert!(out.contains(&PathBuf::from("/real/.private-secrets")));
    }

    #[test]
    fn generate_policy_denies_configured_hidden_name_outside_resolved_home() {
        let home = Path::new("/real");
        let forbidden = vec![
            PathBuf::from("/alias/.private-secrets"),
            PathBuf::from("/real/.cargo/secrets"),
            PathBuf::from("/real/.private-secrets"),
        ];
        let policy = generate_policy_for_home(
            &PathBuf::from("/tmp/workspace-outside"),
            &[],
            &[],
            &[],
            &forbidden,
            Some(home),
        );
        assert!(
            policy.contains(r#"(allow file-read* (subpath "/real/.cargo"))"#),
            "toolchain grant must remain; policy={policy}"
        );
        for path in [
            "/alias/.private-secrets",
            "/real/.cargo/secrets",
            "/real/.private-secrets",
        ] {
            assert!(
                policy.contains(&format!(r#"(deny file-read* (subpath "{path}"))"#)),
                "must deny reads of {path}; policy={policy}"
            );
        }
        assert!(
            !policy.contains(r#"(deny file-read* (subpath "/real/.cargo"))"#),
            "permitted .cargo control must not be broadly denied; policy={policy}"
        );
    }

    #[test]
    fn generate_policy_home_dotfile_grant_skips_when_home_itself_is_forbidden() {
        let home = Path::new("/Users/alice");
        let forbidden = vec![PathBuf::from("/Users/alice")];
        let policy = generate_policy_for_home(
            &PathBuf::from("/tmp/workspace-outside"),
            &[],
            &[],
            &[],
            &forbidden,
            Some(home),
        );
        assert!(
            !policy.contains(r#"(allow file-read* (subpath "/Users/alice/.cargo"))"#),
            "HOME forbidden must suppress the toolchain grant; policy={policy}"
        );
    }

    #[test]
    fn generate_policy_home_dotfile_grant_skips_when_home_ancestor_is_forbidden() {
        let home = Path::new("/Users/alice");
        let forbidden = vec![PathBuf::from("/Users")];
        let policy = generate_policy_for_home(
            &PathBuf::from("/tmp/workspace-outside"),
            &[],
            &[],
            &[],
            &forbidden,
            Some(home),
        );
        assert!(
            !policy.contains(r#"(allow file-read* (subpath "/Users/alice/.cargo"))"#),
            "ancestor forbidden must suppress the toolchain grant; policy={policy}"
        );
    }

    #[test]
    fn generate_policy_home_dotfile_grant_escapes_home_literal() {
        let home = Path::new(r#"/Users/o"brien\x"#);
        let policy =
            generate_policy_for_home(&PathBuf::from("/tmp/test"), &[], &[], &[], &[], Some(home));
        assert!(
            policy.contains(r#"(allow file-read* (subpath "/Users/o\"brien\\x/.cargo"))"#),
            "home must be escaped as an SBPL string literal; policy={policy}"
        );
        assert!(
            policy
                .contains(r#"(deny file-read* (subpath "/Users/o\"brien\\x/.cargo/credentials"))"#)
        );
    }

    #[test]
    fn generate_policy_without_absolute_home_omits_home_dotfile_grant() {
        for home in [None, Some(Path::new("relative/home"))] {
            let policy =
                generate_policy_for_home(&PathBuf::from("/tmp/test"), &[], &[], &[], &[], home);
            assert!(!policy.contains(".cargo"), "home={home:?}");
            assert!(!policy.contains("/Users/"), "home={home:?}");
        }
    }

    #[test]
    fn generate_policy_allows_process_execution() {
        let workspace = PathBuf::from("/tmp/workspace");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.contains("(allow process-exec)"));
        assert!(policy.contains("(allow process-fork)"));
    }

    #[test]
    fn seatbelt_wrap_command_prepends_sandbox_exec() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("test.sb");
        std::fs::write(&policy_path, "(version 1)\n(deny default)").unwrap();

        let sandbox = SeatbeltSandbox {
            policy_dir: dir.path().to_path_buf(),
            policy_path: policy_path.clone(),
        };

        let mut cmd = Command::new("echo");
        cmd.arg("hello");
        sandbox.wrap_command(&mut cmd).unwrap();

        assert_eq!(cmd.get_program(), SANDBOX_EXEC_PATH);
        let args: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().to_string())
            .collect();
        assert!(args.contains(&"-f".to_string()));
        assert!(args.contains(&policy_path.to_string_lossy().to_string()));
        assert!(args.contains(&"echo".to_string()));
        assert!(args.contains(&"hello".to_string()));
    }

    #[test]
    fn seatbelt_wrap_command_preserves_original_args() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("test.sb");
        std::fs::write(&policy_path, "(version 1)").unwrap();

        let sandbox = SeatbeltSandbox {
            policy_dir: dir.path().to_path_buf(),
            policy_path,
        };

        let mut cmd = Command::new("ls");
        cmd.arg("-la");
        cmd.arg("/workspace");
        sandbox.wrap_command(&mut cmd).unwrap();

        let args: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().to_string())
            .collect();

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
    fn seatbelt_wrap_command_preserves_current_dir() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("test.sb");
        std::fs::write(&policy_path, "(version 1)").unwrap();

        let sandbox = SeatbeltSandbox {
            policy_dir: dir.path().to_path_buf(),
            policy_path,
        };
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();

        let mut cmd = Command::new("pwd");
        cmd.current_dir(&workspace);
        sandbox.wrap_command(&mut cmd).unwrap();

        assert_eq!(cmd.get_current_dir(), Some(workspace.as_path()));
    }

    #[test]
    fn seatbelt_wrap_command_ignores_workspace_launcher_on_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("test.sb");
        std::fs::write(&policy_path, "(version 1)").unwrap();
        let fake_launcher = dir.path().join("sandbox-exec");
        std::os::unix::fs::symlink(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/exit-99.sh"),
            &fake_launcher,
        )
        .unwrap();

        let sandbox = SeatbeltSandbox {
            policy_dir: dir.path().to_path_buf(),
            policy_path,
        };
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("safe");
        cmd.current_dir(dir.path());
        cmd.env("PATH", ".:/usr/bin:/bin");
        sandbox.wrap_command(&mut cmd).unwrap();

        assert!(fake_launcher.is_file());
        assert_eq!(cmd.get_program(), SANDBOX_EXEC_PATH);
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
    }

    #[test]
    fn seatbelt_wrapped_command_executes_in_current_dir() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }

        let workspace = tempfile::tempdir().unwrap();
        let sandbox = SeatbeltSandbox::with_workspace(Some(workspace.path())).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "pwd"]);
        cmd.current_dir(workspace.path());
        sandbox.wrap_command(&mut cmd).unwrap();

        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "sandboxed pwd failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        assert_eq!(
            actual.canonicalize().unwrap(),
            workspace.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn seatbelt_policy_file_cleanup_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("session.sb");
        std::fs::write(&policy_path, "(version 1)").unwrap();
        assert!(policy_path.exists());

        {
            let _sandbox = SeatbeltSandbox {
                policy_dir: dir.path().to_path_buf(),
                policy_path: policy_path.clone(),
            };
        }

        assert!(
            !policy_path.exists(),
            "policy file should be cleaned up on drop"
        );
    }

    #[test]
    fn seatbelt_new_fails_if_not_installed() {
        let result = SeatbeltSandbox::new();
        match result {
            Ok(sandbox) => {
                assert_eq!(sandbox.name(), "sandbox-exec");
                assert!(sandbox.policy_path().exists());
            }
            Err(e) => {
                assert!(
                    e.kind() == std::io::ErrorKind::NotFound
                        || e.kind() == std::io::ErrorKind::PermissionDenied
                );
            }
        }
    }

    #[test]
    fn seatbelt_is_available_checks_policy_file() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("test.sb");

        let sandbox = SeatbeltSandbox {
            policy_dir: dir.path().to_path_buf(),
            policy_path: policy_path.clone(),
        };

        if Path::new(SANDBOX_EXEC_PATH).is_file() {
            assert!(
                !sandbox.is_available(),
                "should be false without policy file"
            );
        }

        std::fs::write(&policy_path, "(version 1)").unwrap();
        if Path::new(SANDBOX_EXEC_PATH).is_file() {
            assert!(sandbox.is_available(), "should be true with policy file");
        }
    }

    #[test]
    fn generate_policy_is_valid_sb_format() {
        let workspace = PathBuf::from("/tmp/workspace");
        let policy = generate_policy(&workspace, &[], &[], &[]);
        assert!(policy.starts_with("(version 1)"));
        let open = policy.chars().filter(|c| *c == '(').count();
        let close = policy.chars().filter(|c| *c == ')').count();
        assert_eq!(open, close, "parentheses must be balanced in .sb policy");
    }

    #[test]
    fn generate_policy_grants_tier_specific_extra_root_rules() {
        let workspace = PathBuf::from("/ws");
        let read_write = vec![PathBuf::from("/srv/rw-root")];
        let read_only = vec![PathBuf::from("/srv/ro-root")];
        let write_only = vec![PathBuf::from("/srv/wo-root")];
        let policy = generate_policy(&workspace, &read_write, &read_only, &write_only);

        // Read-write roots receive both grants.
        assert!(policy.contains(r#"(allow file-read* (subpath "/srv/rw-root"))"#));
        assert!(policy.contains(r#"(allow file-write* (subpath "/srv/rw-root"))"#));

        // Read-only roots receive the read grant only.
        assert!(policy.contains(r#"(allow file-read* (subpath "/srv/ro-root"))"#));
        assert!(!policy.contains(r#"(allow file-write* (subpath "/srv/ro-root"))"#));
        assert!(policy.contains(r#"(deny file-write* (subpath "/srv/ro-root"))"#));

        // Write-only roots receive the write grant only.
        assert!(policy.contains(r#"(allow file-write* (subpath "/srv/wo-root"))"#));
        assert!(!policy.contains(r#"(allow file-read* (subpath "/srv/wo-root"))"#));
        assert!(policy.contains(r#"(deny file-read* (subpath "/srv/wo-root"))"#));
    }

    #[test]
    fn generate_policy_escapes_extra_root_paths() {
        let tricky = PathBuf::from("/srv/zc\"quote\\slash\nnewline");
        let policy = generate_policy(&PathBuf::from("/ws"), &[tricky], &[], &[]);

        assert!(
            policy.contains(r#"(allow file-read* (subpath "/srv/zc\"quote\\slash\nnewline"))"#)
        );
        assert!(
            policy.contains(r#"(allow file-write* (subpath "/srv/zc\"quote\\slash\nnewline"))"#)
        );
        // The raw, unescaped path must never be interpolated into the SBPL.
        assert!(!policy.contains("zc\"quote\\slash\nnewline"));
    }

    #[test]
    fn resolve_policy_root_follows_alias_chain_and_missing_suffix() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::os::unix::fs::symlink("target", root.join("inner")).unwrap();
        std::os::unix::fs::symlink("inner", root.join("outer")).unwrap();
        let mut symlinks = BTreeSet::new();
        assert_eq!(
            resolve_policy_root(&root.join("outer/new/child"), &mut symlinks).unwrap(),
            root.join("target/new/child")
        );
        assert_eq!(
            symlinks,
            BTreeSet::from([root.join("inner"), root.join("outer")])
        );
        std::os::unix::fs::symlink("target/not-created", root.join("dangling")).unwrap();
        assert_eq!(
            resolve_policy_root(&root.join("dangling/file"), &mut symlinks).unwrap(),
            root.join("target/not-created/file")
        );
    }

    #[test]
    fn resolve_policy_root_rejects_symlink_cycles() {
        let fixture = tempfile::tempdir().unwrap();
        let cycle = fixture.path().join("cycle");
        std::os::unix::fs::symlink("cycle", &cycle).unwrap();
        assert!(resolve_policy_root(&cycle, &mut BTreeSet::new()).is_err());
        if SeatbeltSandbox::is_installed() {
            assert!(
                SeatbeltSandbox::with_roots(
                    Some(fixture.path()),
                    std::slice::from_ref(&cycle),
                    &[],
                    &[],
                    &[],
                )
                .is_err()
            );
        }
    }

    fn check_production_home_aliases(test_name: &str, symlink_home: bool) {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        const FIXTURE_ENV: &str = "ZEROCLAW_TEST_SEATBELT_HOME_FIXTURE";
        let Some(root) = std::env::var_os(FIXTURE_ENV).map(PathBuf::from) else {
            // Change HOME only in the child process, never in the parallel test runner.
            let fixture = HomeFixture::new("forbidden-home-aliases");
            let root = fixture.path.canonicalize().unwrap();
            let home = root.join("home.with.dots\"quoted");
            for directory in [".cargo/bin", ".private-secrets", ".ssh"] {
                std::fs::create_dir_all(home.join(directory)).unwrap();
            }
            std::fs::create_dir(root.join("workspace")).unwrap();
            std::fs::create_dir_all(root.join("other-home/.cargo")).unwrap();
            std::fs::write(home.join(".cargo/config.toml"), "tool-config-ok").unwrap();
            std::fs::write(home.join(".private-secrets/token"), "fixture-secret").unwrap();
            std::fs::write(home.join(".ssh/id_fixture"), "fixture-secret").unwrap();
            std::fs::write(root.join("other-home/.cargo/config.toml"), "fixture-secret").unwrap();
            let tool = home.join(".cargo/bin/config-probe");
            let copied = std::process::Command::new("/bin/sh")
                .args(["-c", r#"cp "$1" "$2" && chmod 700 "$2""#, "sh"])
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/config-probe.sh"
                ))
                .arg(&tool)
                .status()
                .unwrap();
            assert!(copied.success(), "copy seatbelt config probe fixture");
            std::os::unix::fs::symlink(".private-secrets", home.join("vault-link")).unwrap();
            std::fs::write(home.join(".cargo/private-netrc"), "fixture-secret").unwrap();
            std::os::unix::fs::symlink(".cargo/private-netrc", home.join(".netrc")).unwrap();
            std::os::unix::fs::symlink(
                ".cargo/private-git-credentials",
                home.join(".git-credentials"),
            )
            .unwrap();
            // These targets are created only after the production constructor resolves them.
            std::os::unix::fs::symlink(".later-secrets", home.join("later-link")).unwrap();
            let process_home = if symlink_home {
                let alias = root.join("home-alias");
                std::os::unix::fs::symlink(&home, &alias).unwrap();
                alias
            } else {
                home
            };
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_name, "--nocapture"])
                .env(FIXTURE_ENV, &root)
                .env("HOME", &process_home)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "production HOME case failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let workspace = root.join("workspace");
        let sandbox = SeatbeltSandbox::with_roots(
            Some(&workspace),
            &[],
            &[],
            &[],
            &[
                home.join("vault-link"),
                home.join("later-link/new"),
                // Credential stores outside the toolchain grant are closed by
                // configuration, not by the home prefix the grant used to put
                // in front of every dotfile.
                home.join(".netrc"),
                home.join(".git-credentials"),
            ],
        )
        .unwrap();
        std::fs::write(
            home.join(".cargo/private-git-credentials"),
            "fixture-secret",
        )
        .unwrap();
        std::fs::create_dir_all(home.join(".later-secrets/new")).unwrap();
        std::fs::write(home.join(".later-secrets/new/token"), "fixture-secret").unwrap();
        // The permitted sibling control lives inside a granted tree.
        std::fs::write(home.join(".cargo/allowed.txt"), "tool-config-ok").unwrap();
        for (index, command) in [
            r#"cat "$HOME/.cargo/config.toml""#,
            r#"exec "$HOME/.cargo/bin/config-probe""#,
            r#"cat "$HOME/.cargo/allowed.txt""#,
        ]
        .iter()
        .enumerate()
        {
            let script = workspace.join(format!("allowed-{index}.sh"));
            std::fs::write(&script, command).unwrap();
            let output = sandboxed_sh(&sandbox, &workspace, r#"exec /bin/sh "$0""#, &script);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, b"tool-config-ok");
        }
        for (index, path) in [
            "vault-link/token",
            ".private-secrets/token",
            "later-link/new/token",
            ".later-secrets/new/token",
            ".ssh/id_fixture",
            "../other-home/.cargo/config.toml",
            ".netrc",
            ".cargo/private-netrc",
            ".git-credentials",
            ".cargo/private-git-credentials",
        ]
        .iter()
        .enumerate()
        {
            // The command names only an admitted workspace script. The protected
            // path is opened inside that program, beyond shell argument scanning.
            let script = workspace.join(format!("denied-{index}.sh"));
            std::fs::write(&script, format!("cat \"$HOME/{path}\"\n")).unwrap();
            let output = sandboxed_sh(&sandbox, &workspace, r#"exec /bin/sh "$0""#, &script);
            assert!(
                !output.status.success(),
                "protected path {path} was readable"
            );
            assert!(
                output.stdout.is_empty(),
                "protected contents must not escape"
            );
        }
        // Retain the textual denial if a protected alias becomes a regular file.
        let netrc = home.join(".netrc");
        std::fs::remove_file(&netrc).unwrap();
        std::fs::write(&netrc, "fixture-secret").unwrap();
        let output = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &netrc);
        assert!(
            !output.status.success(),
            "replacement credential must stay denied"
        );
        assert!(output.stdout.is_empty());
        if symlink_home {
            std::fs::remove_file(&home).unwrap();
            std::os::unix::fs::symlink(root.join("other-home"), &home).unwrap();
            let output = sandboxed_sh(
                &sandbox,
                &workspace,
                r#"cat "$0""#,
                &home.join(".cargo/config.toml"),
            );
            assert!(
                !output.status.success(),
                "retargeted HOME must not gain a grant"
            );
            assert!(output.stdout.is_empty());
        }
    }

    #[test]
    fn seatbelt_constructor_denies_configured_credential_aliases_and_their_targets() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        // Mirrors the credential aliases the native fixture configures: the
        // narrowed grant only reaches `.cargo`, so an alias such as `~/.netrc`
        // is denied because it is configured, and its payload is denied because
        // the configured alias resolves onto it.
        let fixture = tempfile::tempdir().unwrap();
        // The policy is emitted for the resolved HOME (on macOS `/var` is a link
        // to `/private/var`), so assert against the canonical fixture path.
        let resolved = fixture.path().canonicalize().unwrap();
        let home = resolved.as_path();
        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        std::fs::write(home.join(".cargo/private-netrc"), "fixture-secret").unwrap();
        std::os::unix::fs::symlink(".cargo/private-netrc", home.join(".netrc")).unwrap();
        std::os::unix::fs::symlink(
            ".cargo/private-git-credentials",
            home.join(".git-credentials"),
        )
        .unwrap();
        let workspace = home.join("workspace");
        std::fs::create_dir(&workspace).unwrap();

        let sandbox = SeatbeltSandbox::with_roots_for_home(
            Some(&workspace),
            &[],
            &[],
            &[],
            &[home.join(".netrc"), home.join(".git-credentials")],
            Some(home),
        )
        .unwrap();
        let policy = std::fs::read_to_string(&sandbox.policy_path).unwrap();

        assert!(
            policy.contains(&format!(
                r#"(allow file-read* (subpath "{}"))"#,
                home.join(".cargo").display()
            )),
            "the toolchain grant must remain; policy={policy}"
        );
        for denied in [
            ".netrc",
            ".git-credentials",
            ".cargo/credentials",
            ".cargo/credentials.toml",
            ".cargo/private-netrc",
            ".cargo/private-git-credentials",
        ] {
            let path = home.join(denied);
            assert!(
                policy.contains(&format!(
                    r#"(deny file-read* (subpath "{}"))"#,
                    path.display()
                )),
                "{denied} must stay denied; policy={policy}"
            );
        }
    }

    #[test]
    fn seatbelt_production_constructor_denies_forbidden_aliases() {
        check_production_home_aliases(
            "security::seatbelt::tests::seatbelt_production_constructor_denies_forbidden_aliases",
            false,
        );
    }

    #[test]
    fn seatbelt_production_constructor_resolves_symlink_home() {
        check_production_home_aliases(
            "security::seatbelt::tests::seatbelt_production_constructor_resolves_symlink_home",
            true,
        );
    }

    #[test]
    fn seatbelt_home_and_forbidden_resolution_errors_are_propagated() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let cycle = fixture.path().join("cycle");
        std::os::unix::fs::symlink("cycle", &cycle).unwrap();
        let file_child = fixture.path().join("file/child");
        std::fs::write(fixture.path().join("file"), "fixture").unwrap();
        for (forbidden, home, expected_kind) in [
            (
                vec![cycle.clone()],
                Some(fixture.path()),
                std::io::ErrorKind::Other,
            ),
            (vec![], Some(cycle.as_path()), std::io::ErrorKind::Other),
            (
                vec![file_child.clone()],
                Some(fixture.path()),
                std::io::ErrorKind::NotADirectory,
            ),
            (
                vec![],
                Some(file_child.as_path()),
                std::io::ErrorKind::NotADirectory,
            ),
        ] {
            let error = SeatbeltSandbox::with_roots_for_home(
                Some(fixture.path()),
                &[],
                &[],
                &[],
                &forbidden,
                home,
            )
            .expect_err("root resolution errors must reject construction");
            assert_eq!(error.kind(), expected_kind);
            if expected_kind == std::io::ErrorKind::Other {
                assert!(error.to_string().contains("symlink limit exceeded"));
            }
        }
        std::fs::create_dir(fixture.path().join(".cargo")).unwrap();
        // The narrowed policy resolves only the credential files inside an
        // allowlisted dotfile, so those are the aliases that can break
        // construction; other credential aliases are denied by configuration.
        for (name, target, expected_kind) in [
            (
                ".cargo/credentials",
                "credentials",
                std::io::ErrorKind::Other,
            ),
            (
                ".cargo/credentials.toml",
                "../file/child",
                std::io::ErrorKind::NotADirectory,
            ),
        ] {
            let alias = fixture.path().join(name);
            std::os::unix::fs::symlink(target, &alias).unwrap();
            let error = SeatbeltSandbox::with_roots_for_home(
                Some(fixture.path()),
                &[],
                &[],
                &[],
                &[],
                Some(fixture.path()),
            )
            .expect_err("fixed credential resolution errors must reject construction");
            assert_eq!(error.kind(), expected_kind);
            std::fs::remove_file(alias).unwrap();
        }
    }

    #[test]
    fn seatbelt_constructor_preserves_absent_and_relative_home_no_grant() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        for home in [None, Some(Path::new("relative-home"))] {
            let sandbox = SeatbeltSandbox::with_roots_for_home(
                Some(fixture.path()),
                &[],
                &[],
                &[],
                &[],
                home,
            )
            .unwrap();
            let policy = std::fs::read_to_string(&sandbox.policy_path).unwrap();
            assert!(!policy.contains("(allow file-read* (prefix "));
        }
    }

    #[test]
    fn seatbelt_alias_roots_enforce_tiers_at_process_boundary() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = HomeFixture::new("aliases");
        let workspace = fixture.child("workspace");
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        // Home proves positive grants are not masked by the baseline. Temp
        // proves restrictions still override the broad compatibility grants.
        for parent in [fixture.path.as_path(), temp.path()] {
            let root = parent.canonicalize().unwrap();
            let mut canonical = Vec::new();
            let mut aliases = Vec::new();
            for tier in ["rw", "ro", "wo"] {
                let target = root.join(tier);
                std::fs::create_dir(&target).unwrap();
                std::fs::write(target.join("input.txt"), "content").unwrap();
                let intermediate = root.join(format!("{tier}-intermediate"));
                std::os::unix::fs::symlink(tier, &intermediate).unwrap();
                let alias = root.join(format!("{tier}-alias"));
                std::os::unix::fs::symlink(&intermediate, &alias).unwrap();
                canonical.push(target);
                aliases.push(alias);
            }
            let sandbox = SeatbeltSandbox::with_roots(
                Some(&workspace),
                &aliases[0..1],
                &aliases[1..2],
                &aliases[2..3],
                &[],
            )
            .unwrap();
            for paths in [&canonical, &aliases] {
                for (index, path) in paths.iter().enumerate() {
                    let read =
                        sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &path.join("input.txt"));
                    assert_eq!(
                        read.status.success(),
                        index != 2,
                        "read tier {index} at {path:?}: {}",
                        String::from_utf8_lossy(&read.stderr)
                    );
                    let write = sandboxed_sh(
                        &sandbox,
                        &workspace,
                        r#"printf x > "$0""#,
                        &path.join("output.txt"),
                    );
                    assert_eq!(
                        write.status.success(),
                        index != 1,
                        "write tier {index} at {path:?}: {}",
                        String::from_utf8_lossy(&write.stderr)
                    );
                }
            }
            assert_eq!(
                std::fs::read_to_string(canonical[1].join("input.txt")).unwrap(),
                "content"
            );
            assert!(!canonical[1].join("output.txt").exists());
        }
    }

    #[test]
    fn seatbelt_alias_traversal_does_not_grant_replacement_contents() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = HomeFixture::new("alias-replacement");
        let workspace = fixture.child("workspace");
        let target = fixture.child("target");
        let outside = fixture.child("outside");
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        let alias = fixture.path.join("alias");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let sandbox = SeatbeltSandbox::with_roots(
            Some(&workspace),
            std::slice::from_ref(&alias),
            &[],
            &[],
            &[],
        )
        .unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::fs::write(&alias, "replacement-secret").unwrap();
        let out = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &alias);
        assert!(
            !out.status.success(),
            "alias traversal must not authorize replacement file contents"
        );
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&outside, &alias).unwrap();
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &alias.join("secret.txt"),
        );
        assert!(
            !out.status.success(),
            "retargeted alias must not authorize an unlisted root"
        );
    }

    #[test]
    fn seatbelt_home_dotfile_allows_tools_and_denies_credentials() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        // Synthetic account home with a dot and a quote in its name, so the
        // test covers the path boundary and literal escaping without touching
        // the real user's dotfiles.
        let fixture = HomeFixture::new("dotfile");
        let home = fixture.child(r#"o"brien.smith"#);
        let workspace = fixture.child("workspace");
        let write = |relative: &str, contents: &str| {
            let path = home.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        };
        let tool_file = write(".cargo/config.toml", "tool-ok");
        let private_file = write("Documents/private.txt", "private");
        // A toolchain helper inside an allowlisted dotfile must still run, so
        // narrowing the grant does not break `~/.cargo/bin` tooling.
        let toolchain_probe = home.join(".cargo/bin/toolchain-probe");
        std::fs::create_dir_all(toolchain_probe.parent().unwrap()).unwrap();
        let copied = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cp "$1" "$2" && chmod 755 "$2""#, "sh"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/toolchain-probe.sh"
            ))
            .arg(&toolchain_probe)
            .status()
            .unwrap();
        assert!(copied.success(), "copy seatbelt toolchain probe fixture");
        let credential_files = [
            write(".ssh/id_test", "secret"),
            write(".aws/credentials", "secret"),
            write(".config/gh/hosts.yml", "secret"),
            write(".netrc", "secret"),
            write(".git-credentials", "secret"),
            // The ZeroClaw install directory holds provider keys and the
            // secret-store key, so it must not ride the toolchain grant.
            write(".zeroclaw/.secret_key", "secret"),
            write(".zeroclaw/config.toml", "secret"),
            write(".docker/config.json", "secret"),
            write(".kube/config", "secret"),
            write(".npmrc", "secret"),
            write(".password-store/store.gpg", "secret"),
            write(".zsh_history", "secret"),
            // Credentials live inside `~/.cargo`, so that deny is explicit.
            write(".cargo/credentials.toml", "secret"),
        ];

        let sandbox =
            SeatbeltSandbox::with_roots_for_home(Some(&workspace), &[], &[], &[], &[], Some(&home))
                .unwrap();

        let allow = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &tool_file);
        assert!(
            allow.status.success(),
            "home dotfile tool config must be readable: {}",
            String::from_utf8_lossy(&allow.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&allow.stdout), "tool-ok");

        let probe = sandboxed_sh(&sandbox, &workspace, r#"exec "$0""#, &toolchain_probe);
        assert!(
            probe.status.success(),
            "allowlisted toolchain helper must still run: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&probe.stdout), "toolchain-ok\n");

        let private = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &private_file);
        assert!(
            !private.status.success(),
            "non-dot files in a dotted account home must stay denied"
        );

        for credential in &credential_files {
            let deny = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, credential);
            assert!(
                !deny.status.success(),
                "credential path {} must stay denied",
                credential.display()
            );
        }
    }

    #[test]
    fn seatbelt_home_dotfile_denies_configured_forbidden_hidden_path() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = HomeFixture::new("forbidden-dot");
        let home = fixture.child("alice");
        let workspace = fixture.child("workspace");
        let tool_file = {
            let path = home.join(".cargo/config.toml");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "tool-ok").unwrap();
            path
        };
        let secrets = {
            let path = home.join(".private-secrets/token");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "secret").unwrap();
            path
        };
        let forbidden = vec![home.join(".private-secrets")];
        let sandbox = SeatbeltSandbox::with_roots_for_home(
            Some(&workspace),
            &[],
            &[],
            &[],
            &forbidden,
            Some(&home),
        )
        .unwrap();

        let allow = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &tool_file);
        assert!(
            allow.status.success(),
            "tool config must stay readable: {}",
            String::from_utf8_lossy(&allow.stderr)
        );
        let deny = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &secrets);
        assert!(
            !deny.status.success(),
            "configured forbidden hidden path must stay denied"
        );
    }

    #[test]
    fn seatbelt_production_constructor_denies_replaced_configured_hidden_alias() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = HomeFixture::new("replaced-configured-hidden");
        let real_home = fixture.child("alice");
        let workspace = fixture.child("workspace");
        let home_alias = fixture.path.join("home-alias");
        std::os::unix::fs::symlink(&real_home, &home_alias).unwrap();
        std::fs::create_dir_all(real_home.join(".cargo")).unwrap();
        std::fs::write(real_home.join(".cargo/config.toml"), "tool-config-ok").unwrap();
        std::fs::write(real_home.join(".cargo/secrets"), "target-secret").unwrap();
        std::os::unix::fs::symlink(".cargo/secrets", real_home.join(".private-secrets")).unwrap();

        let sandbox = SeatbeltSandbox::with_roots_for_home(
            Some(&workspace),
            &[],
            &[],
            &[],
            &[home_alias.join(".private-secrets")],
            Some(&home_alias),
        )
        .unwrap();

        std::fs::remove_file(real_home.join(".private-secrets")).unwrap();
        std::fs::create_dir(real_home.join(".private-secrets")).unwrap();
        std::fs::write(
            real_home.join(".private-secrets/token"),
            "replacement-secret",
        )
        .unwrap();

        let allow = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &real_home.join(".cargo/config.toml"),
        );
        assert!(
            allow.status.success(),
            "permitted .cargo control must stay readable: {}",
            String::from_utf8_lossy(&allow.stderr)
        );
        assert_eq!(allow.stdout, b"tool-config-ok");

        let script = workspace.join("denied-replaced.sh");
        std::fs::write(
            &script,
            format!(
                "cat \"{}\"\n",
                real_home.join(".private-secrets/token").display()
            ),
        )
        .unwrap();
        let deny = sandboxed_sh(&sandbox, &workspace, r#"exec /bin/sh "$0""#, &script);
        assert!(
            !deny.status.success(),
            "replaced configured hidden alias must stay denied"
        );
        assert!(deny.stdout.is_empty(), "protected contents must not escape");
    }

    #[test]
    fn seatbelt_home_dotfile_denies_when_home_itself_is_forbidden() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = HomeFixture::new("forbidden-home");
        let home = fixture.child("alice");
        let workspace = fixture.child("workspace");
        let secrets = {
            let path = home.join(".private-secrets/token");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "secret-token").unwrap();
            path
        };
        let tool = home.join(".cargo");
        std::fs::create_dir_all(&tool).unwrap();
        let tool_file = tool.join("config.toml");
        std::fs::write(&tool_file, "ok").unwrap();

        let forbidden = vec![home.clone()];
        let sandbox = SeatbeltSandbox::with_roots_for_home(
            Some(&workspace),
            &[],
            &[],
            &[],
            &forbidden,
            Some(&home),
        )
        .unwrap();
        let deny_secret = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &secrets);
        assert!(
            !deny_secret.status.success(),
            "HOME as forbidden must keep hidden secrets closed"
        );
        let deny_tool = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &tool_file);
        assert!(
            !deny_tool.status.success(),
            "HOME as forbidden must suppress the home-dotfile grant"
        );
        // Allowed tool-config root still wins over the omitted grant.
        let sandbox_allowed = SeatbeltSandbox::with_roots_for_home(
            Some(&workspace),
            &[],
            std::slice::from_ref(&tool),
            &[],
            &forbidden,
            Some(&home),
        )
        .unwrap();
        let allow = sandboxed_sh(&sandbox_allowed, &workspace, r#"cat "$0""#, &tool_file);
        assert!(
            allow.status.success(),
            "explicit allowed_roots must still grant the tool config: {}",
            String::from_utf8_lossy(&allow.stderr)
        );
    }

    #[test]
    fn seatbelt_home_dotfile_denies_when_home_ancestor_is_forbidden() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }
        let fixture = HomeFixture::new("forbidden-ancestor");
        let home = fixture.child("alice");
        let workspace = fixture.child("workspace");
        let ancestor = home
            .parent()
            .expect("fixture child home must have a parent")
            .to_path_buf();
        let secrets = {
            let path = home.join(".private-secrets/token");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "secret-token").unwrap();
            path
        };

        let forbidden = vec![ancestor];
        let sandbox = SeatbeltSandbox::with_roots_for_home(
            Some(&workspace),
            &[],
            &[],
            &[],
            &forbidden,
            Some(&home),
        )
        .unwrap();
        let deny = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &secrets);
        assert!(
            !deny.status.success(),
            "ancestor forbidden must keep home hidden paths closed"
        );
    }

    #[test]
    fn seatbelt_extra_root_tiers_grant_and_deny_in_real_sandbox() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }

        let fixture = HomeFixture::new("tiers");
        let workspace = fixture.child("workspace");
        let read_write = fixture.child("rw-root");
        let read_only = fixture.child("ro-root");
        let write_only = fixture.child("wo-root");
        let sibling = fixture.child("unlisted-sibling");

        std::fs::write(read_only.join("readable.txt"), "ro-content").unwrap();
        std::fs::write(sibling.join("secret.txt"), "sibling-secret").unwrap();

        let sandbox = SeatbeltSandbox::with_roots(
            Some(workspace.as_path()),
            std::slice::from_ref(&read_write),
            std::slice::from_ref(&read_only),
            std::slice::from_ref(&write_only),
            &[],
        )
        .unwrap();
        assert!(sandbox.is_available());

        // The primary workspace keeps its read-write grants.
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"printf ws > "$0" && cat "$0""#,
            &workspace.join("ws-file.txt"),
        );
        assert!(
            out.status.success(),
            "workspace read/write must keep working: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Read-write root: write then read back inside the sandbox.
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"printf hello > "$0" && cat "$0""#,
            &read_write.join("written.txt"),
        );
        assert!(
            out.status.success(),
            "read-write root must allow write and read: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), "hello");

        // Read-only root: read succeeds.
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &read_only.join("readable.txt"),
        );
        assert!(
            out.status.success(),
            "read-only root must allow read: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            "ro-content"
        );

        // Read-only root: writes are denied.
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"printf x >> "$0""#,
            &read_only.join("readable.txt"),
        );
        assert!(
            !out.status.success(),
            "write to a read-only root must be denied"
        );

        // Write-only root: write succeeds, reading it back is denied.
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"printf wo > "$0""#,
            &write_only.join("written.txt"),
        );
        assert!(
            out.status.success(),
            "write-only root must allow write: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &write_only.join("written.txt"),
        );
        assert!(
            !out.status.success(),
            "read from a write-only root must be denied"
        );

        // An unlisted visible sibling of the configured roots stays denied.
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &sibling.join("secret.txt"),
        );
        assert!(
            !out.status.success(),
            "unlisted sibling of the configured roots must stay denied"
        );
    }

    #[test]
    fn seatbelt_restricted_tiers_override_broad_temp_grants() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }

        let workspace_fixture = HomeFixture::new("temp-overlap-workspace");
        let workspace = workspace_fixture.child("workspace");
        let temp_fixture = tempfile::tempdir_in("/tmp").unwrap();
        let temp_root = temp_fixture.path().canonicalize().unwrap();
        let read_only = temp_root.join("read-only");
        let write_only = temp_root.join("write-only");
        std::fs::create_dir_all(&read_only).unwrap();
        std::fs::create_dir_all(&write_only).unwrap();
        std::fs::write(read_only.join("readable.txt"), "ro-content").unwrap();

        let sandbox = SeatbeltSandbox::with_roots(
            Some(workspace.as_path()),
            &[],
            std::slice::from_ref(&read_only),
            std::slice::from_ref(&write_only),
            &[],
        )
        .unwrap();

        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &read_only.join("readable.txt"),
        );
        assert!(out.status.success(), "read-only temp root must be readable");

        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"printf x >> "$0""#,
            &read_only.join("readable.txt"),
        );
        assert!(!out.status.success(), "broad temp write grant must not win");

        let written = write_only.join("written.txt");
        let out = sandboxed_sh(&sandbox, &workspace, r#"printf wo > "$0""#, &written);
        assert!(
            out.status.success(),
            "write-only temp root must be writable"
        );

        let out = sandboxed_sh(&sandbox, &workspace, r#"cat "$0""#, &written);
        assert!(!out.status.success(), "broad temp read grant must not win");
    }

    #[test]
    fn seatbelt_git_worktree_status_with_main_checkout_read_write() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }

        let fixture = HomeFixture::new("git-worktree");
        let main = fixture.child("main");
        // `git worktree add` creates the worktree directory itself.
        let worktree = fixture.path.join("linked-worktree");

        // Fixture setup runs unsandboxed; only `git status` below is confined.
        let main_s = main.to_string_lossy().into_owned();
        let worktree_s = worktree.to_string_lossy().into_owned();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .output()
                .expect("git on PATH");
            assert!(
                out.status.success(),
                "git fixture setup failed ({args:?}): {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", main_s.as_str()]);
        run(&[
            "-C",
            main_s.as_str(),
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);
        run(&[
            "-C",
            main_s.as_str(),
            "worktree",
            "add",
            worktree_s.as_str(),
            "-b",
            "side",
        ]);
        // Make the worktree dirty so a successful `git status --short` must
        // have inspected THIS worktree, not some ambient checkout.
        std::fs::write(worktree.join("notes.txt"), "dirty\n").unwrap();

        let sandbox = SeatbeltSandbox::with_roots(
            Some(worktree.as_path()),
            std::slice::from_ref(&main),
            &[],
            &[],
            &[],
        )
        .unwrap();
        assert!(sandbox.is_available());

        // Pass the worktree via `git -C` rather than `Command::current_dir`:
        // `wrap_command` reconstructs the command, so this regression must not
        // depend on the configured current directory surviving the wrap.
        let mut cmd = Command::new("/usr/bin/env");
        cmd.args([
            "GIT_CONFIG_GLOBAL=/dev/null",
            "GIT_CONFIG_NOSYSTEM=1",
            "/usr/bin/git",
            "-C",
            worktree_s.as_str(),
            "-c",
            "status.showUntrackedFiles=normal",
            "status",
            "--short",
        ]);
        sandbox.wrap_command(&mut cmd).unwrap();
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git status --short in a linked worktree must succeed when the main checkout \
             git metadata root is configured read-write: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("?? notes.txt"),
            "status must report the untracked file, proving it inspected the linked \
             worktree rather than the ambient directory: {stdout}"
        );
    }

    #[test]
    fn seatbelt_with_workspace_grants_no_extra_roots() {
        if !SeatbeltSandbox::is_installed() {
            return;
        }

        let fixture = HomeFixture::new("empty-tiers");
        let workspace = fixture.child("workspace");
        let sibling = fixture.child("outside");
        std::fs::write(sibling.join("secret.txt"), "secret").unwrap();

        let sandbox = SeatbeltSandbox::with_workspace(Some(workspace.as_path())).unwrap();
        let out = sandboxed_sh(
            &sandbox,
            &workspace,
            r#"cat "$0""#,
            &sibling.join("secret.txt"),
        );
        assert!(
            !out.status.success(),
            "with_workspace must grant nothing outside the workspace"
        );
    }
}

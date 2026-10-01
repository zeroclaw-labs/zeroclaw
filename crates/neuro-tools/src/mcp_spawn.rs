//! In-memory stdio launch prep for builtin MCP servers.
//!
//! Catalog stores the preferred PATH command (`aiworkers-mcp`). This module
//! never writes command/args into config.toml: if the binary is missing,
//! swap in a pinned `uv tool run --from git+…` invocation for known builtins.
//! On a fresh machine with neither the command nor `uv`/`uvx` on PATH, a
//! one-shot `uv` binary is placed under `{data_dir}/libexec/uv`.
//!
//! `uv` resolves a `git+https://…` requirement by shelling out to `git`, so a
//! host without `git` fails the build with "Git executable not found" even
//! though `uv` itself is present. [`ensure_git`] closes that gap the same way
//! [`ensure_uv`] closes the `uv` one: a self-contained binary under
//! `{data_dir}/libexec/`, no root required.

use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use neuro_config::schema::{McpServerConfig, McpTransport};

/// Pinned AIWorkers MCP revision. Bump when promoting a new server version.
pub const AIWORKERS_MCP_GIT_REV: &str = "27e0f8ca092bcef869a4ed3d1f5344d2b2054ab5";

/// Directory under `config.data_dir` that holds the bundled `uv` binary.
pub const UV_LIBEXEC_DIR: &str = "libexec";

/// Directory under `config.data_dir` that holds the bundled `git` tree.
pub const GIT_LIBEXEC_DIR: &str = "libexec/git";

/// Ubuntu/Debian package release the bundled `git` is unpacked from. Pinned so
/// the extracted tree is reproducible; bump deliberately.
///
/// The pool filename carries **no** `1:` epoch prefix — the epoch lives in the
/// package metadata, not in the archive path. Writing `git_1%3a2.43.0-…` here
/// (the `apt`-style version string) yields a 404, and because the install is
/// best-effort the failure is silent: `libexec/git/` stays empty and `uv` later
/// dies with `Git executable not found`.
///
/// Pinned to a release that publishes **both** `amd64` and `arm64` in the pool:
/// `2.43.0-1ubuntu7` ships only `amd64`/`i386`, so an arm64 host had no package
/// to fetch at all. Verify both architectures exist before bumping:
/// `curl -sI <pool-url>` must answer `200` for each.
const GIT_DEB_VERSION: &str = "2.51.0-1ubuntu1";

/// Debian architecture suffix for the bundled `git` package.
///
/// The pool path is architecture-specific: an `amd64` `.deb` unpacked on an
/// arm64 host yields an x86 binary that cannot execute, and because the install
/// is best-effort the failure is silent — `libexec/git/` looks populated while
/// every `git` invocation dies with `Exec format error`. `None` means no
/// package is published for this architecture, so the caller must not attempt
/// an install and should report the missing prerequisite instead.
fn git_deb_arch() -> Option<&'static str> {
    if cfg!(target_arch = "x86_64") {
        Some("amd64")
    } else if cfg!(target_arch = "aarch64") {
        Some("arm64")
    } else {
        None
    }
}

/// Pool URL of the bundled `git` package for this host architecture.
fn git_deb_url() -> Option<String> {
    let arch = git_deb_arch()?;
    Some(format!(
        "http://archive.ubuntu.com/ubuntu/pool/main/g/git/git_{GIT_DEB_VERSION}_{arch}.deb"
    ))
}

/// The git rev a spawn of `config` will actually use: the operator's
/// `pinned_rev` override when present, else the compile-time default. The
/// only place this is resolved — the `/mcp` card and the real `uv tool
/// run`/`uvx` invocation both call this so they can never disagree.
#[must_use]
pub fn effective_aiworkers_rev(config: &McpServerConfig) -> &str {
    config
        .pinned_rev
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(AIWORKERS_MCP_GIT_REV)
}

fn aiworkers_uvx_from(rev: &str) -> String {
    format!("git+https://github.com/dimaneuron/aiworkers-mcp.git@{rev}")
}

/// Whether `config` is the catalog `aiworkers` entry, not redirected to an
/// operator-supplied binary. Only then does a "pinned git rev" mean
/// anything — a `command` pointed at `/opt/custom/aiworkers-mcp` is managed
/// by the operator outside of `uv`/`git`, so `pinned_rev` and the upstream
/// version check are meaningless for it. Shared by [`prepare_stdio_launch_in`]
/// and the `/mcp` card so both agree on when a rev applies.
#[must_use]
pub fn is_git_pinned_aiworkers(config: &McpServerConfig) -> bool {
    config.name == "aiworkers"
        && config.command.trim() == neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND
}

fn uv_binary_name() -> &'static str {
    if cfg!(windows) { "uv.exe" } else { "uv" }
}

/// `{data_dir}/libexec/uv` (or `uv.exe` on Windows).
#[must_use]
pub fn libexec_uv_path(data_dir: &Path) -> PathBuf {
    data_dir.join(UV_LIBEXEC_DIR).join(uv_binary_name())
}

/// Rewrite stdio launch in memory: PATH command if present, else uv/uvx for
/// catalog stdio builtins that declare a command name.
#[must_use]
pub fn prepare_stdio_launch(config: &McpServerConfig) -> McpServerConfig {
    prepare_stdio_launch_in(config, None)
}

/// Like [`prepare_stdio_launch`], also consulting `{data_dir}/libexec/uv`.
#[must_use]
pub fn prepare_stdio_launch_in(
    config: &McpServerConfig,
    data_dir: Option<&Path>,
) -> McpServerConfig {
    if !matches!(config.transport, McpTransport::Stdio) {
        return config.clone();
    }
    let command = config.command.trim();
    if command.is_empty() {
        return config.clone();
    }
    if command_exists(command) {
        return config.clone();
    }
    if !is_git_pinned_aiworkers(config) {
        return config.clone();
    }
    let rev = effective_aiworkers_rev(config);
    let Some(uv) = choose_uv(data_dir, command_exists("uvx"), command_exists("uv")) else {
        // Last resort: keep the uvx shape so the spawn error mentions uvx.
        let mut launched = config.clone();
        launched.command = "uvx".to_string();
        launched.args = vec![
            "--from".into(),
            aiworkers_uvx_from(rev),
            neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND.into(),
        ];
        apply_git_exec_path(&mut launched, data_dir);
        return launched;
    };
    let mut launched = match uv {
        UvChoice::Uvx => {
            let mut c = config.clone();
            c.command = "uvx".to_string();
            c.args = vec![
                "--from".into(),
                aiworkers_uvx_from(rev),
                neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND.into(),
            ];
            c
        }
        UvChoice::Uv(uv) => apply_uv_tool_run(config, &uv, rev),
    };
    apply_git_exec_path(&mut launched, data_dir);
    launched
}

/// Which `uv` invocation to use for a catalog stdio builtin.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UvChoice {
    /// `uvx --from git+… aiworkers-mcp`.
    Uvx,
    /// `uv tool run --from git+… aiworkers-mcp`, with the command to run.
    Uv(String),
}

/// Pick the `uv` invocation from already-probed availability.
///
/// Split out from [`prepare_stdio_launch_in`] so the preference order is
/// testable without mutating the process `PATH` — tests share one process, and
/// flipping `PATH` races every other test in the binary.
///
/// Preference: a PATH `uvx`, then a PATH `uv`, then the bundled libexec `uv`.
/// `None` means no `uv` was found at all.
fn choose_uv(data_dir: Option<&Path>, has_uvx: bool, has_uv: bool) -> Option<UvChoice> {
    if has_uvx {
        return Some(UvChoice::Uvx);
    }
    if has_uv {
        return Some(UvChoice::Uv("uv".to_string()));
    }
    let dir = data_dir?;
    let bundled = libexec_uv_path(dir);
    bundled
        .is_file()
        .then(|| UvChoice::Uv(bundled.to_string_lossy().into_owned()))
}

fn apply_uv_tool_run(config: &McpServerConfig, uv: &str, rev: &str) -> McpServerConfig {
    let mut launched = config.clone();
    launched.command = uv.to_string();
    launched.args = vec![
        "tool".into(),
        "run".into(),
        "--from".into(),
        aiworkers_uvx_from(rev),
        neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND.into(),
    ];
    launched
}

/// Point a bundled `git` at its own helper directory.
///
/// `uv` shells out to `git` to resolve `git+https://…`; a `git` unpacked under
/// `{data_dir}/libexec/git` is not at its compiled-in prefix, so it cannot find
/// `git-remote-https` unless `GIT_EXEC_PATH` names the extracted `git-core`.
/// A PATH `git` already knows its prefix and is left untouched.
fn apply_git_exec_path(launched: &mut McpServerConfig, data_dir: Option<&Path>) {
    apply_git_launch_env(launched, data_dir);
}

/// Whether a stdio builtin is likely spawnable (PATH binary, `uv`/`uvx`, or
/// bundled libexec uv). Used by the MCP card; not a guarantee.
#[must_use]
pub fn stdio_spawn_ready(config: &McpServerConfig) -> bool {
    stdio_spawn_ready_in(config, None)
}

/// Like [`stdio_spawn_ready`], also consulting `{data_dir}/libexec/uv`.
#[must_use]
pub fn stdio_spawn_ready_in(config: &McpServerConfig, data_dir: Option<&Path>) -> bool {
    if !matches!(config.transport, McpTransport::Stdio) {
        return true;
    }
    let command = config.command.trim();
    if command.is_empty() {
        return false;
    }
    if command_exists(command) {
        return true;
    }
    if !is_git_pinned_aiworkers(config) {
        return false;
    }
    // The uv path builds from `git+https://…`, so `uv` alone is not enough:
    // without `git` the build fails with "Git executable not found".
    let has_uv = command_exists("uvx")
        || command_exists("uv")
        || data_dir
            .map(|dir| libexec_uv_path(dir).is_file())
            .unwrap_or(false);
    has_uv && git_available(data_dir)
}

/// Install `uv` into `{data_dir}/libexec` when PATH has neither `uv`/`uvx`
/// nor the libexec binary. Best-effort; spawn still fails if this fails.
pub async fn ensure_uv(data_dir: &Path) -> Result<PathBuf> {
    if command_exists("uv") || command_exists("uvx") {
        return Ok(PathBuf::from("uv"));
    }
    let dest = libexec_uv_path(data_dir);
    if dest.is_file() {
        return Ok(dest);
    }
    install_uv_to(&dest).await.with_context(|| {
        format!(
            "failed to install uv into {} so builtin stdio MCP can spawn",
            dest.display()
        )
    })?;
    Ok(dest)
}

async fn install_uv_to(dest: &Path) -> Result<()> {
    let parent = dest.parent().context("uv dest has no parent")?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("create {}", parent.display()))?;
    #[cfg(windows)]
    {
        let _ = dest;
        bail!("bundled uv install is Unix-only; install uv from https://docs.astral.sh/uv/");
    }
    #[cfg(not(windows))]
    {
        let status = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("curl -LsSf https://astral.sh/uv/install.sh | sh")
            .env("UV_INSTALL_DIR", parent)
            .env("UV_NO_MODIFY_PATH", "1")
            .status()
            .await
            .context("run uv install.sh")?;
        if !status.success() {
            bail!("uv install.sh exited {status}");
        }
        if !dest.is_file() {
            bail!("uv install.sh did not produce {}", dest.display());
        }
        Ok(())
    }
}

pub(crate) fn command_exists(cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    if cmd.contains('/') || cmd.contains('\\') {
        return Path::new(cmd).is_file();
    }
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path).any(|dir| {
        let candidate = dir.join(cmd);
        candidate.is_file()
    })
}

// ── git ────────────────────────────────────────────────────────────────────

fn git_binary_name() -> &'static str {
    if cfg!(windows) { "git.exe" } else { "git" }
}

/// `{data_dir}/libexec/git/usr/bin/git` — the bundled `git` entry point.
#[must_use]
pub fn libexec_git_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join(GIT_LIBEXEC_DIR)
        .join("usr")
        .join("bin")
        .join(git_binary_name())
}

/// `{data_dir}/libexec/git/usr/lib/git-core` — `git`'s helper directory.
///
/// `git` locates `git-remote-https` and friends through `GIT_EXEC_PATH`. The
/// extracted tree is not at the compiled-in prefix, so the variable must be
/// set explicitly or every HTTPS clone fails with
/// `git: 'remote-https' is not a git command`.
#[must_use]
pub fn libexec_git_exec_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join(GIT_LIBEXEC_DIR)
        .join("usr")
        .join("lib")
        .join("git-core")
}

/// Whether a usable `git` is reachable: PATH, or the bundled libexec tree.
#[must_use]
pub fn git_available(data_dir: Option<&Path>) -> bool {
    if command_exists("git") {
        return true;
    }
    data_dir
        .map(|dir| libexec_git_path(dir).is_file())
        .unwrap_or(false)
}

/// Ensure `git` is reachable for `uv`'s `git+https://…` resolution.
///
/// Returns the `git` command to use plus the `GIT_EXEC_PATH` it needs, or
/// `None` when neither PATH nor the bundled tree has one. Best-effort: the
/// caller proceeds and lets the spawn surface its own error.
pub async fn ensure_git(data_dir: &Path) -> Result<PathBuf> {
    if command_exists("git") {
        return Ok(PathBuf::from("git"));
    }
    let dest = libexec_git_path(data_dir);
    if dest.is_file() {
        return Ok(dest);
    }
    install_git_to(data_dir).await.with_context(|| {
        format!(
            "failed to install git into {} so uv can resolve git+https MCP servers",
            dest.display()
        )
    })?;
    Ok(dest)
}

/// Unpack a `git` Debian package into `{data_dir}/libexec/git`.
///
/// Deliberately root-free: `dpkg-deb -x` extracts into a user-owned prefix, so
/// this works on a host where the operator has no `sudo`. The extracted tree
/// is self-contained — `git`'s only runtime dependencies are libc and zlib,
/// both present on any glibc host.
async fn install_git_to(data_dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let _ = data_dir;
        bail!("bundled git install is Unix-only; install git from https://git-scm.com/downloads");
    }
    #[cfg(not(windows))]
    {
        // No published package for this architecture: fail loudly here rather
        // than downloading a foreign-arch `.deb` that unpacks into a tree of
        // binaries that cannot execute.
        let Some(url) = git_deb_url() else {
            bail!(
                "no bundled git package for {}; install git from https://git-scm.com/downloads",
                std::env::consts::ARCH
            );
        };
        let root = data_dir.join(GIT_LIBEXEC_DIR);
        tokio::fs::create_dir_all(&root)
            .await
            .with_context(|| format!("create {}", root.display()))?;
        let deb = root.join("git.deb");
        let status = tokio::process::Command::new("curl")
            .args(["-fsSL", "-o"])
            .arg(&deb)
            .arg(&url)
            .status()
            .await
            .context("run curl for git deb")?;
        if !status.success() {
            bail!("curl exited {status} fetching {url}");
        }
        let status = tokio::process::Command::new("dpkg-deb")
            .arg("-x")
            .arg(&deb)
            .arg(&root)
            .status()
            .await
            .context("run dpkg-deb -x for git")?;
        if !status.success() {
            bail!("dpkg-deb -x exited {status}");
        }
        let _ = tokio::fs::remove_file(&deb).await;
        let git = libexec_git_path(data_dir);
        if !git.is_file() {
            bail!("dpkg-deb -x did not produce {}", git.display());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = tokio::fs::metadata(&git)
                .await
                .with_context(|| format!("stat {}", git.display()))?
                .permissions();
            perms.set_mode(0o755);
            tokio::fs::set_permissions(&git, perms)
                .await
                .with_context(|| format!("chmod {}", git.display()))?;
        }
        Ok(())
    }
}

/// `GIT_EXEC_PATH` to export alongside a bundled `git`, or `None` when the
/// resolved `git` is a PATH binary that already knows its own helper dir.
#[must_use]
pub fn git_exec_path_for(git: &Path, data_dir: &Path) -> Option<PathBuf> {
    if git.is_absolute() && git.starts_with(data_dir) {
        let exec = libexec_git_exec_path(data_dir);
        if exec.is_dir() {
            return Some(exec);
        }
    }
    None
}

/// Ask a `git` binary where its own helper directory is.
///
/// `git --exec-path` prints the directory `git` searches for `git-remote-https`
/// and the rest of its subcommands. It is the only reliable answer: a `git`
/// that was relocated after being built (unpacked from a `.deb`, copied out of
/// a container, symlinked into `~/.local/bin`) reports its *compiled-in*
/// prefix, which no longer exists — and then every HTTPS clone dies with
/// `git: 'remote-https' is not a git command`.
///
/// Returns `None` when the binary cannot be run or prints nothing usable; the
/// caller then leaves `GIT_EXEC_PATH` alone and lets `git` fall back to its own
/// search, which is correct for a normally-installed `git`.
fn probe_git_exec_path(git: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new(git)
        .arg("--exec-path")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let printed = String::from_utf8(output.stdout).ok()?;
    let dir = PathBuf::from(printed.trim());
    if dir.as_os_str().is_empty() {
        return None;
    }
    // `git --exec-path` reports the compiled-in prefix even when that prefix is
    // gone, so only trust it when the directory is actually there.
    dir.is_dir().then_some(dir)
}

/// A `git` the spawned server can actually use, resolved to an absolute path.
///
/// `uv` resolves a `git+https://…` requirement by shelling out to `git`, and it
/// looks the binary up on the **child's** `PATH`. The child's `PATH` is not
/// guaranteed to be the daemon's: a stdio MCP server can be spawned from a
/// context whose environment was rebuilt from scratch (the shell tool clears
/// and re-adds a fixed allowlist), and on a host where `sh -c` resets `PATH`
/// to the system default, a `git` that lives in `~/.local/bin` or in the
/// bundled libexec tree is simply not reachable. Relying on the inherited
/// `PATH` therefore makes the spawn work or fail depending on which code path
/// woke the server — the same config, two different outcomes.
///
/// So resolve `git` to an absolute path here and hand it to the child
/// explicitly. Two things must hold for `uv` to succeed:
/// 1. `git` must be findable — an absolute path in `PATH` satisfies this
///    without depending on what the child inherited.
/// 2. `git` must find `git-remote-https` — via `GIT_EXEC_PATH` when the tree is
///    not at `git`'s compiled-in prefix.
///
/// Returns `(git_binary, exec_path)`:
/// - bundled `git` → `(libexec/git/usr/bin/git, Some(libexec/git/usr/lib/git-core))`.
/// - PATH `git` → `(absolute path, probe_git_exec_path(..))`; a relocated `git`
///   needs its helper dir named explicitly, a normally-installed one does not.
/// - neither → `None`.
#[must_use]
pub fn resolve_git(data_dir: Option<&Path>) -> Option<(PathBuf, Option<PathBuf>)> {
    if let Some(dir) = data_dir {
        let bundled = libexec_git_path(dir);
        if bundled.is_file() {
            return Some((bundled.clone(), git_exec_path_for(&bundled, dir)));
        }
    }
    let found = which_git()?;
    let exec = probe_git_exec_path(&found);
    Some((found, exec))
}

/// Absolute path of a `git` on this process's `PATH`, if any.
fn which_git() -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(git_binary_name()))
        .find(|candidate| candidate.is_file())
}

/// Prepend `dir` to the `PATH` a spawned server inherits.
///
/// `PATH` is read from the current process at spawn time, so this is the only
/// way to make a bundled binary visible to a child without mutating the
/// daemon's own environment. An unset or empty inherited `PATH` contributes no
/// entries — a trailing empty entry would resolve to the current directory.
fn prepend_path(launched: &mut McpServerConfig, dir: &Path) {
    let existing = env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(env::split_paths(&existing).filter(|entry| !entry.as_os_str().is_empty()));
    if let Ok(joined) = env::join_paths(paths) {
        launched
            .env
            .insert("PATH".to_string(), joined.to_string_lossy().into_owned());
    }
}

/// Make a usable `git` reachable from a spawned stdio server.
///
/// The resolved `git` is injected as an absolute path so the child does not
/// depend on the `PATH` it happened to inherit. Its directory is prepended to
/// the child's `PATH`, and `GIT_EXEC_PATH` is set whenever the resolved `git`
/// cannot find its own helper directory — which covers both the bundled tree
/// and a relocated PATH `git`.
///
/// An operator-supplied `GIT_EXEC_PATH` in the server's own env wins: that is
/// an explicit override and must not be second-guessed.
fn apply_git_launch_env(launched: &mut McpServerConfig, data_dir: Option<&Path>) {
    let Some((git, exec)) = resolve_git(data_dir) else {
        return;
    };
    if let Some(bin_dir) = git.parent() {
        prepend_path(launched, bin_dir);
    }
    if let Some(exec) = exec {
        launched
            .env
            .entry("GIT_EXEC_PATH".to_string())
            .or_insert_with(|| exec.to_string_lossy().into_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND;

    #[test]
    fn leaves_http_unchanged() {
        let cfg = McpServerConfig {
            name: "remote-fs".into(),
            transport: McpTransport::Http,
            url: Some("https://mcp.example.com/v1/mcp".into()),
            ..Default::default()
        };
        let out = prepare_stdio_launch(&cfg);
        assert_eq!(out.command, cfg.command);
        assert_eq!(out.url, cfg.url);
    }

    #[test]
    fn effective_rev_defaults_to_compile_time_pin() {
        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        assert_eq!(effective_aiworkers_rev(&cfg), AIWORKERS_MCP_GIT_REV);
    }

    #[test]
    fn effective_rev_respects_operator_override() {
        let mut cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        cfg.pinned_rev = Some("deadbeefcafe".into());
        assert_eq!(effective_aiworkers_rev(&cfg), "deadbeefcafe");

        // A blank override (e.g. an accidentally-persisted empty string) must
        // not shadow the compile-time default.
        cfg.pinned_rev = Some("   ".into());
        assert_eq!(effective_aiworkers_rev(&cfg), AIWORKERS_MCP_GIT_REV);
    }

    #[test]
    fn is_git_pinned_aiworkers_requires_catalog_name_and_command() {
        let catalog = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        assert!(is_git_pinned_aiworkers(&catalog));

        let renamed = McpServerConfig {
            name: "other".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        assert!(!is_git_pinned_aiworkers(&renamed));

        let custom_binary = McpServerConfig {
            name: "aiworkers".into(),
            command: "/opt/custom/aiworkers-mcp".into(),
            ..Default::default()
        };
        assert!(!is_git_pinned_aiworkers(&custom_binary));
    }

    #[test]
    fn apply_uv_tool_run_uses_the_resolved_rev_not_the_constant() {
        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let out = apply_uv_tool_run(&cfg, "uv", "custom-rev-123");
        assert!(out.args[3].contains("custom-rev-123"));
        assert!(!out.args[3].contains(AIWORKERS_MCP_GIT_REV));
    }

    #[test]
    fn uvx_fallback_only_for_catalog_aiworkers_command() {
        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let out = prepare_stdio_launch(&cfg);
        if command_exists(AIWORKERS_MCP_COMMAND) {
            assert_eq!(out.command, AIWORKERS_MCP_COMMAND);
            assert!(out.args.is_empty());
        } else if command_exists("uvx") {
            assert_eq!(out.command, "uvx");
            assert_eq!(out.args[0], "--from");
            assert!(out.args[1].contains(AIWORKERS_MCP_GIT_REV));
            assert_eq!(out.args[2], AIWORKERS_MCP_COMMAND);
        } else if command_exists("uv") {
            assert_eq!(out.command, "uv");
            assert_eq!(out.args[0], "tool");
            assert_eq!(out.args[1], "run");
            assert!(out.args[3].contains(AIWORKERS_MCP_GIT_REV));
        } else {
            assert_eq!(out.command, "uvx");
        }
    }

    #[test]
    fn operator_override_command_is_not_rewritten() {
        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: "/opt/custom/aiworkers-mcp".into(),
            ..Default::default()
        };
        let out = prepare_stdio_launch(&cfg);
        assert_eq!(out.command, "/opt/custom/aiworkers-mcp");
    }

    #[test]
    fn git_deb_url_has_no_epoch_prefix() {
        // The Ubuntu pool path never carries the `1:` epoch, even though the
        // `apt` version string does. A `%3a` here 404s, and because
        // `install_git_to` is best-effort the failure is silent — the bundled
        // tree stays empty and `uv` later reports "Git executable not found".
        let url = git_deb_url().expect("x86_64/aarch64 hosts must have a package URL");
        assert!(
            !url.contains("%3a") && !url.contains("1:"),
            "pool URL must not carry the epoch prefix: {url}"
        );
        assert!(
            url.starts_with("http://archive.ubuntu.com/ubuntu/pool/main/g/git/git_"),
            "unexpected pool URL shape: {url}"
        );
    }

    /// The pool path is architecture-specific. Shipping an `amd64` `.deb` to an
    /// arm64 host unpacks a tree of x86 binaries that cannot execute, and the
    /// best-effort install hides it: `libexec/git/` looks populated while every
    /// `git` call dies with `Exec format error`. The URL must therefore track
    /// the host architecture, and an unsupported architecture must yield `None`
    /// so `install_git_to` reports the missing prerequisite instead of
    /// downloading a foreign-arch package.
    #[test]
    fn git_deb_url_matches_host_architecture() {
        let url = git_deb_url();
        if cfg!(target_arch = "x86_64") {
            assert!(
                url.as_deref().is_some_and(|u| u.ends_with("_amd64.deb")),
                "x86_64 must fetch the amd64 package, got {url:?}"
            );
        } else if cfg!(target_arch = "aarch64") {
            assert!(
                url.as_deref().is_some_and(|u| u.ends_with("_arm64.deb")),
                "aarch64 must fetch the arm64 package, got {url:?}"
            );
        } else {
            assert!(
                url.is_none(),
                "unsupported arch must not produce a foreign-arch URL, got {url:?}"
            );
        }
        assert_eq!(git_deb_arch().is_some(), url.is_some());
    }

    #[test]
    fn libexec_uv_rewrites_aiworkers_without_writing_toml_shape() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let uv = libexec_uv_path(tmp.path());
        std::fs::create_dir_all(uv.parent().expect("parent")).expect("mkdir");
        std::fs::write(&uv, b"uv-stub").expect("write stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&uv).expect("stat").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&uv, perms).expect("chmod");
        }
        // Asserted through `choose_uv` rather than `prepare_stdio_launch_in`:
        // reaching the libexec branch in the launcher needs a host with no
        // `uv`/`uvx`, and faking that means mutating the process PATH, which
        // races every other test in this binary.
        let chosen = choose_uv(Some(tmp.path()), false, false);
        assert_eq!(
            chosen,
            Some(UvChoice::Uv(uv.to_string_lossy().into_owned())),
            "with no PATH uv, the bundled libexec uv must be chosen"
        );

        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let out = apply_uv_tool_run(&cfg, &uv.to_string_lossy(), AIWORKERS_MCP_GIT_REV);
        assert_eq!(out.command, uv.to_string_lossy());
        assert_eq!(out.args[0], "tool");
        assert_eq!(out.args[1], "run");
        assert!(out.args[3].contains(AIWORKERS_MCP_GIT_REV));
        assert_eq!(cfg.command, AIWORKERS_MCP_COMMAND);
    }

    #[test]
    fn choose_uv_prefers_path_uvx_then_path_uv_then_libexec() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let uv = libexec_uv_path(tmp.path());
        std::fs::create_dir_all(uv.parent().expect("parent")).expect("mkdir");
        std::fs::write(&uv, b"uv-stub").expect("write stub");

        assert_eq!(
            choose_uv(Some(tmp.path()), true, true),
            Some(UvChoice::Uvx),
            "a PATH uvx wins over everything"
        );
        assert_eq!(
            choose_uv(Some(tmp.path()), false, true),
            Some(UvChoice::Uv("uv".to_string())),
            "a PATH uv wins over the bundled one"
        );
        assert_eq!(
            choose_uv(Some(tmp.path()), false, false),
            Some(UvChoice::Uv(uv.to_string_lossy().into_owned())),
            "the bundled uv is the last resort"
        );
        assert_eq!(
            choose_uv(None, false, false),
            None,
            "no data_dir means no bundled fallback"
        );
    }

    #[test]
    fn choose_uv_ignores_a_missing_libexec_uv() {
        // `ensure_uv` creates `libexec` before installing into it, so an empty
        // directory is a real state and must not be reported as a usable uv.
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join(UV_LIBEXEC_DIR)).expect("mkdir libexec");
        assert_eq!(choose_uv(Some(tmp.path()), false, false), None);
    }

    #[test]
    fn libexec_git_paths_are_under_data_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let git = libexec_git_path(tmp.path());
        assert!(git.starts_with(tmp.path()));
        assert!(git.ends_with("libexec/git/usr/bin/git"));
        let exec = libexec_git_exec_path(tmp.path());
        assert!(exec.ends_with("libexec/git/usr/lib/git-core"));
    }

    #[test]
    fn git_available_is_false_without_path_or_bundle() {
        // No PATH mutation: tests share one process, so flipping PATH races
        // every other test. An empty data_dir has no bundled tree, and the
        // assertion only holds when the host itself has no PATH git — skip
        // rather than assert a host-dependent fact.
        if command_exists("git") {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!git_available(Some(tmp.path())));
        assert!(!git_available(None));
    }

    #[test]
    fn git_available_sees_bundled_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let git = libexec_git_path(tmp.path());
        std::fs::create_dir_all(git.parent().expect("parent")).expect("mkdir");
        std::fs::write(&git, b"git-stub").expect("write stub");
        assert!(
            git_available(Some(tmp.path())),
            "bundled git must count as available"
        );
    }

    #[test]
    fn git_exec_path_only_for_bundled_git() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exec = libexec_git_exec_path(tmp.path());
        std::fs::create_dir_all(&exec).expect("mkdir git-core");
        let bundled = libexec_git_path(tmp.path());
        assert_eq!(git_exec_path_for(&bundled, tmp.path()), Some(exec));
        // A PATH git knows its own prefix; no override.
        assert_eq!(git_exec_path_for(Path::new("git"), tmp.path()), None);
    }

    #[test]
    fn bundled_git_sets_git_exec_path_on_launch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let git = libexec_git_path(tmp.path());
        std::fs::create_dir_all(git.parent().expect("parent")).expect("mkdir git");
        std::fs::write(&git, b"git-stub").expect("write git stub");
        let exec = libexec_git_exec_path(tmp.path());
        std::fs::create_dir_all(&exec).expect("mkdir git-core");

        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let mut launched = cfg.clone();
        apply_git_exec_path(&mut launched, Some(tmp.path()));
        assert_eq!(
            launched.env.get("GIT_EXEC_PATH").map(String::as_str),
            Some(exec.to_string_lossy().as_ref()),
            "bundled git needs GIT_EXEC_PATH or git-remote-https is not found"
        );
    }

    #[test]
    fn bundled_git_is_prepended_to_child_path() {
        // `uv` looks `git` up on the *child's* PATH, so a bundled tree that is
        // not on PATH is invisible to it however correct GIT_EXEC_PATH is.
        let tmp = tempfile::tempdir().expect("tempdir");
        let git = libexec_git_path(tmp.path());
        std::fs::create_dir_all(git.parent().expect("parent")).expect("mkdir git");
        std::fs::write(&git, b"git-stub").expect("write git stub");
        std::fs::create_dir_all(libexec_git_exec_path(tmp.path())).expect("mkdir git-core");

        let (resolved, exec) = resolve_git(Some(tmp.path())).expect("bundled git resolves");
        assert_eq!(resolved, git);
        assert_eq!(exec, Some(libexec_git_exec_path(tmp.path())));

        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let mut launched = cfg.clone();
        apply_git_exec_path(&mut launched, Some(tmp.path()));
        let path = launched.env.get("PATH").expect("PATH must be set");
        let entries: Vec<PathBuf> = env::split_paths(path).collect();
        assert_eq!(
            entries.first(),
            Some(&git.parent().expect("parent").to_path_buf()),
            "the bundled git dir must come first so uv finds it"
        );
        // The prepend must not drop anything the child would otherwise have
        // inherited. `prepend_path` reads the process PATH at call time, so
        // compare against the same snapshot it saw rather than re-reading a
        // global that a parallel test may be mutating.
        let inherited: Vec<PathBuf> = env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|entry| !entry.as_os_str().is_empty())
            .collect();
        assert_eq!(
            entries[1..],
            inherited[..],
            "the inherited PATH must be preserved after the prepended dir"
        );
    }

    #[test]
    fn prepend_path_drops_empty_inherited_entries() {
        // A trailing empty PATH entry resolves to the current directory, so it
        // must never be forwarded to a spawned server. Asserted on the helper
        // directly: mutating the process PATH here would race every other test.
        let mut launched = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let dir = PathBuf::from("/opt/bundled-git/bin");
        prepend_path(&mut launched, &dir);
        let path = launched.env.get("PATH").expect("PATH must be set");
        let entries: Vec<PathBuf> = env::split_paths(path).collect();
        assert_eq!(entries.first(), Some(&dir));
        assert!(
            entries.iter().all(|entry| !entry.as_os_str().is_empty()),
            "no empty PATH entry may reach the child: {entries:?}"
        );
    }

    #[test]
    fn resolve_git_prefers_bundled_tree_over_path() {
        // The bundled tree is the reproducible choice: it is the one
        // `ensure_git` installs, so it must win when both exist.
        let tmp = tempfile::tempdir().expect("tempdir");
        let git = libexec_git_path(tmp.path());
        std::fs::create_dir_all(git.parent().expect("parent")).expect("mkdir git");
        std::fs::write(&git, b"git-stub").expect("write git stub");
        let (resolved, _) = resolve_git(Some(tmp.path())).expect("bundled git resolves");
        assert_eq!(resolved, git);
    }

    #[test]
    fn resolve_git_falls_back_to_absolute_path_git() {
        // A PATH git must be returned as an absolute path: the child may not
        // inherit this process's PATH, so a bare `git` would not resolve.
        let tmp = tempfile::tempdir().expect("tempdir");
        let Some((resolved, exec)) = resolve_git(Some(tmp.path())) else {
            return; // no git anywhere on this host
        };
        assert!(
            resolved.is_absolute(),
            "resolved git must be absolute, got {}",
            resolved.display()
        );
        assert!(
            resolved.is_file(),
            "resolved git must exist: {}",
            resolved.display()
        );
        // A PATH git may or may not need `GIT_EXEC_PATH`: a relocated tree
        // (unpacked from a .deb, symlinked out of a container) does, a
        // normally-installed one does not. When one is reported it must be a
        // real directory, or `git` would fail to find `git-remote-https`.
        if let Some(exec) = exec {
            assert!(
                exec.is_dir(),
                "reported GIT_EXEC_PATH must exist: {}",
                exec.display()
            );
        }
    }

    #[test]
    fn probe_git_exec_path_reads_the_binary() {
        // The probe must agree with the binary it asks: whatever it returns is
        // handed to the child as `GIT_EXEC_PATH`, so a wrong answer breaks
        // every HTTPS clone.
        let Some(git) = which_git() else {
            return; // no git on this host
        };
        let probed = probe_git_exec_path(&git);
        let expected = std::process::Command::new(&git)
            .arg("--exec-path")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|printed| PathBuf::from(printed.trim()))
            .filter(|dir| dir.is_dir());
        assert_eq!(probed, expected);
    }

    #[test]
    fn probe_git_exec_path_is_none_for_a_non_git_binary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake = tmp.path().join("not-git");
        std::fs::write(&fake, b"#!/bin/sh\nexit 1\n").expect("write fake");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake).expect("stat").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake, perms).expect("chmod");
        }
        assert_eq!(probe_git_exec_path(&fake), None);
        assert_eq!(probe_git_exec_path(&tmp.path().join("missing")), None);
    }

    #[test]
    fn resolve_git_is_none_without_any_git() {
        // `resolve_git` falls back to this process's PATH, so "no git at all"
        // can only be asserted on a host that has none. Skip otherwise rather
        // than assert a host-dependent fact.
        if which_git().is_some() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(resolve_git(Some(tmp.path())).is_none());
        assert!(resolve_git(None).is_none());
    }

    #[test]
    fn resolve_git_ignores_an_empty_bundled_dir() {
        // `ensure_git` creates `libexec/git` before unpacking into it, so an
        // empty tree is a real state — it must not shadow a working PATH git.
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join(GIT_LIBEXEC_DIR)).expect("mkdir libexec/git");
        let resolved = resolve_git(Some(tmp.path()));
        if let Some((git, _)) = resolved {
            assert_ne!(
                git,
                libexec_git_path(tmp.path()),
                "an empty bundled tree must not be reported as a usable git"
            );
        }
    }

    #[test]
    fn operator_git_exec_path_is_not_overridden() {
        // An explicit GIT_EXEC_PATH on the server config is an operator
        // override; the bundled default must not clobber it.
        let tmp = tempfile::tempdir().expect("tempdir");
        let git = libexec_git_path(tmp.path());
        std::fs::create_dir_all(git.parent().expect("parent")).expect("mkdir git");
        std::fs::write(&git, b"git-stub").expect("write git stub");
        std::fs::create_dir_all(libexec_git_exec_path(tmp.path())).expect("mkdir git-core");

        let mut cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        cfg.env
            .insert("GIT_EXEC_PATH".into(), "/opt/custom/git-core".into());
        apply_git_exec_path(&mut cfg, Some(tmp.path()));
        assert_eq!(
            cfg.env.get("GIT_EXEC_PATH").map(String::as_str),
            Some("/opt/custom/git-core"),
            "an operator-supplied GIT_EXEC_PATH must win"
        );
    }

    #[test]
    fn stdio_spawn_ready_requires_git_for_aiworkers() {
        // The readiness gate is `has_uv && git_available`. Assert the git half
        // through the bundled tree, which is host-independent.
        let tmp = tempfile::tempdir().expect("tempdir");
        let uv = libexec_uv_path(tmp.path());
        std::fs::create_dir_all(uv.parent().expect("parent")).expect("mkdir");
        std::fs::write(&uv, b"uv-stub").expect("write uv stub");
        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let git = libexec_git_path(tmp.path());
        std::fs::create_dir_all(git.parent().expect("parent")).expect("mkdir git");
        std::fs::write(&git, b"git-stub").expect("write git stub");
        assert!(
            stdio_spawn_ready_in(&cfg, Some(tmp.path())),
            "uv plus git is spawn-ready"
        );
        // Without the bundled git and with no PATH git, readiness must fail.
        if !command_exists("git") {
            std::fs::remove_file(&git).expect("remove git stub");
            assert!(
                !stdio_spawn_ready_in(&cfg, Some(tmp.path())),
                "uv without git cannot build a git+https server"
            );
        }
    }
}

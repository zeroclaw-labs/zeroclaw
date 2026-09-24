//! In-memory stdio launch prep for builtin MCP servers.
//!
//! Catalog stores the preferred PATH command (`aiworkers-mcp`). This module
//! never writes command/args into config.toml: if the binary is missing,
//! swap in a pinned `uv tool run --from git+…` invocation for known builtins.
//! On a fresh machine with neither the command nor `uv`/`uvx` on PATH, a
//! one-shot `uv` binary is placed under `{data_dir}/libexec/uv`.

use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use neuro_config::schema::{McpServerConfig, McpTransport};

/// Pinned AIWorkers MCP revision. Bump when promoting a new server version.
pub const AIWORKERS_MCP_GIT_REV: &str = "27e0f8ca092bcef869a4ed3d1f5344d2b2054ab5";

/// Directory under `config.data_dir` that holds the bundled `uv` binary.
pub const UV_LIBEXEC_DIR: &str = "libexec";

fn aiworkers_uvx_from() -> String {
    format!("git+https://github.com/dimaneuron/aiworkers-mcp.git@{AIWORKERS_MCP_GIT_REV}")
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
    if config.name != "aiworkers" {
        return config.clone();
    }
    if command != neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND {
        return config.clone();
    }
    if command_exists("uvx") {
        let mut launched = config.clone();
        launched.command = "uvx".to_string();
        launched.args = vec![
            "--from".into(),
            aiworkers_uvx_from(),
            neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND.into(),
        ];
        return launched;
    }
    if command_exists("uv") {
        return apply_uv_tool_run(config, "uv");
    }
    if let Some(dir) = data_dir {
        let bundled = libexec_uv_path(dir);
        if bundled.is_file() {
            return apply_uv_tool_run(config, &bundled.to_string_lossy());
        }
    }
    // Last resort: keep the uvx shape so the spawn error mentions uvx.
    let mut launched = config.clone();
    launched.command = "uvx".to_string();
    launched.args = vec![
        "--from".into(),
        aiworkers_uvx_from(),
        neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND.into(),
    ];
    launched
}

fn apply_uv_tool_run(config: &McpServerConfig, uv: &str) -> McpServerConfig {
    let mut launched = config.clone();
    launched.command = uv.to_string();
    launched.args = vec![
        "tool".into(),
        "run".into(),
        "--from".into(),
        aiworkers_uvx_from(),
        neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND.into(),
    ];
    launched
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
    if config.name != "aiworkers" || command != neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND {
        return false;
    }
    command_exists("uvx")
        || command_exists("uv")
        || data_dir
            .map(|dir| libexec_uv_path(dir).is_file())
            .unwrap_or(false)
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

#[cfg(test)]
mod tests {
    use super::*;
    use neuro_config::builtin_mcp::AIWORKERS_MCP_COMMAND;

    #[test]
    fn leaves_http_unchanged() {
        let cfg = McpServerConfig {
            name: "elevenlabs".into(),
            transport: McpTransport::Http,
            url: Some("https://api.elevenlabs.io/v1/mcp".into()),
            ..Default::default()
        };
        let out = prepare_stdio_launch(&cfg);
        assert_eq!(out.command, cfg.command);
        assert_eq!(out.url, cfg.url);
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
        let cfg = McpServerConfig {
            name: "aiworkers".into(),
            command: AIWORKERS_MCP_COMMAND.into(),
            ..Default::default()
        };
        let old_path = env::var_os("PATH");
        // Isolate from host uv/uvx so this asserts libexec, not PATH.
        unsafe {
            env::set_var("PATH", "");
        }
        let out = prepare_stdio_launch_in(&cfg, Some(tmp.path()));
        unsafe {
            match old_path {
                Some(p) => env::set_var("PATH", p),
                None => env::remove_var("PATH"),
            }
        }
        assert_eq!(out.command, uv.to_string_lossy());
        assert_eq!(out.args[0], "tool");
        assert_eq!(out.args[1], "run");
        assert!(out.args[3].contains(AIWORKERS_MCP_GIT_REV));
        assert_eq!(cfg.command, AIWORKERS_MCP_COMMAND);
    }
}

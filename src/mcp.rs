//! CLI: `neuro mcp login|status|logout` for hosted MCP OAuth.

use anyhow::{Result, bail};
use neuro_config::schema::{Config, McpTransport};
use neuro_tools::mcp_oauth::{self, McpOAuthStore};
use std::time::Duration;

use crate::McpCommands;

/// Resolve a `cli-*` Fluent key for MCP CLI output. Mirrors the `mt` helper in
/// `src/memory/cli.rs`: under `agent-runtime` (default, and what CI/release
/// build) this routes through Fluent; without it the runtime i18n crate is
/// absent, so the English `fallback` is used.
#[allow(unused_variables)]
fn mt(key: &str, fallback: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        neuro_runtime::i18n::get_required_cli_string(key)
    }
    #[cfg(not(feature = "agent-runtime"))]
    {
        fallback.to_string() // i18n-exempt: English fallback when Fluent (agent-runtime) is disabled
    }
}

/// `mt` with `{$name}` arguments.
#[allow(unused_variables)]
fn mt_args(key: &str, args: &[(&str, &str)], fallback: &str) -> String {
    #[cfg(feature = "agent-runtime")]
    {
        neuro_runtime::i18n::get_required_cli_string_with_args(key, args)
    }
    #[cfg(not(feature = "agent-runtime"))]
    {
        fallback.to_string() // i18n-exempt: English fallback when Fluent (agent-runtime) is disabled
    }
}

pub async fn handle_command(command: McpCommands, config: &mut Config) -> Result<()> {
    match command {
        McpCommands::Login { name } => Box::pin(login(config, &name)).await,
        McpCommands::Status => Box::pin(status(config)).await,
        McpCommands::Logout { name } => Box::pin(logout(config, &name)).await,
    }
}

async fn login(config: &mut Config, name: &str) -> Result<()> {
    let start = Box::pin(neuro_runtime::ops::connect_mcp_oauth(config, None, name)).await?;
    println!(
        "{}",
        mt_args(
            "cli-mcp-login-open-url",
            &[
                ("server", start.server.as_str()),
                ("url", start.authorize_url.as_str())
            ],
            "Open this URL to authorize MCP '{$server}':\n\n{$url}\n"
        )
    );
    if start.uses_loopback {
        println!(
            "{}",
            mt_args(
                "cli-mcp-login-waiting-loopback",
                &[("uri", start.redirect_uri.as_str())],
                "Waiting for browser redirect on {$uri} (10 minutes)…"
            )
        );
        let server =
            mcp_oauth::wait_loopback_and_complete(config, &start.state, Duration::from_mins(10))
                .await?;
        println!(
            "{}",
            mt_args(
                "cli-mcp-login-authorized",
                &[("server", server.as_str())],
                "Authorized '{$server}'. Restart Neuro to load its tools."
            )
        );
        return Ok(());
    }
    println!(
        "{}",
        mt_args(
            "cli-mcp-login-waiting-browser",
            &[("uri", start.redirect_uri.as_str())],
            "Complete sign-in in the browser. Redirect: {$uri}\nWaiting for tokens…"
        )
    );
    let store = McpOAuthStore::from_config(config);
    let deadline = std::time::Instant::now() + Duration::from_mins(10);
    while std::time::Instant::now() < deadline {
        if store.has_tokens(&start.server).await {
            println!(
                "{}",
                mt_args(
                    "cli-mcp-login-authorized",
                    &[("server", start.server.as_str())],
                    "Authorized '{$server}'. Restart Neuro to load its tools."
                )
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    bail!(
        "{}",
        mt(
            "cli-mcp-login-timeout",
            "timed out waiting for MCP OAuth callback"
        )
    );
}

async fn status(config: &Config) -> Result<()> {
    let store = McpOAuthStore::from_config(config);
    if config.mcp.servers.is_empty() {
        println!(
            "{}",
            mt("cli-mcp-status-none", "No [[mcp.servers]] configured.")
        );
        return Ok(());
    }
    for server in &config.mcp.servers {
        let kind = match server.transport {
            McpTransport::Stdio => "stdio",
            McpTransport::Http => "http",
            McpTransport::Sse => "sse",
        };
        let oauth = if matches!(server.transport, McpTransport::Http | McpTransport::Sse) {
            if store.has_tokens(&server.name).await {
                mt("cli-mcp-status-oauth-yes", "oauth=yes")
            } else {
                mt_args(
                    "cli-mcp-status-oauth-no",
                    &[("name", server.name.as_str())],
                    "oauth=no (neuro mcp login {$name})",
                )
            }
        } else {
            mt("cli-mcp-status-oauth-na", "oauth=n/a")
        };
        println!(
            "{}",
            mt_args(
                "cli-mcp-status-line",
                &[
                    ("name", server.name.as_str()),
                    ("kind", kind),
                    ("oauth", oauth.as_str()),
                ],
                "{$name}  [{$kind}]  {$oauth}"
            )
        );
    }
    if let Some(base) = mcp_oauth::oauth_public_base(config) {
        println!(
            "{}",
            mt_args(
                "cli-mcp-status-base-url",
                &[("base", base.as_str())],
                "oauth_public_base_url = {$base}"
            )
        );
    } else {
        println!(
            "{}",
            mt(
                "cli-mcp-status-base-url-unset",
                "oauth_public_base_url unset (loopback login only)"
            )
        );
    }
    Ok(())
}

async fn logout(config: &Config, name: &str) -> Result<()> {
    let store = McpOAuthStore::from_config(config);
    if store.logout(name).await? {
        println!(
            "{}",
            mt_args(
                "cli-mcp-logout-dropped",
                &[("name", name)],
                "Dropped OAuth tokens for '{$name}'."
            )
        );
    } else {
        println!(
            "{}",
            mt_args(
                "cli-mcp-logout-none",
                &[("name", name)],
                "No stored OAuth tokens for '{$name}'."
            )
        );
    }
    Ok(())
}

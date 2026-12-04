use anyhow::Result;
use zeroclaw_config::agent_aliases::WorkspaceStatus;
use zeroclaw_config::{env_overrides, migration, schema};

use super::{mt, mta};

pub async fn check_agent_aliases(json: bool) -> Result<i32> {
    let (config_dir, data_dir) = schema::resolve_runtime_dirs().await?;
    let config_path = config_dir.join("config.toml");
    let config_path = std::path::absolute(config_path)?;
    let display = config_path.display().to_string();

    let incomplete = |reason: &str| -> Result<i32> {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "status": "incomplete", "config": config_path, "reason": reason,
                })
            );
        } else {
            println!(
                "{}",
                mta(
                    "cli-agent-alias-check-incomplete",
                    &[("path", &display), ("reason", reason)],
                    &format!("Could not check {display}. {reason}"),
                )
            );
        }
        Ok(2)
    };

    let contents = match tokio::fs::read_to_string(&config_path).await {
        Ok(contents) => contents,
        Err(error) => return incomplete(&error.to_string()),
    };
    let mut config = match migration::migrate_to_current(&contents) {
        Ok(config) => config,
        // A TOML parse error can quote complete config values.
        Err(_) => {
            return incomplete(&mt(
                "cli-agent-alias-check-config-unreadable",
                "Review the TOML syntax and the config schema version.",
            ));
        }
    };
    config.config_path = config_path.clone();
    config.data_dir = data_dir;
    let file_aliases: std::collections::HashSet<_> = config.agents.keys().cloned().collect();
    let applied = match env_overrides::apply_env_overrides(&mut config) {
        Ok(applied) => applied,
        // Setters can include environment values in parse errors.
        Err(_) => {
            return incomplete(&mt(
                "cli-agent-alias-check-environment-unreadable",
                "Review the service's ZEROCLAW_ config overrides.",
            ));
        }
    };

    let overrides_for = |alias: &str| {
        let prefix = format!("agents.{alias}.");
        let mut variables: Vec<_> = applied
            .paths
            .iter()
            .filter(|path| path.starts_with(&prefix))
            .map(|path| format!("ZEROCLAW_{}", path.replace('.', "__")))
            .collect();
        variables.sort_unstable();
        variables
    };
    let aliases = config.inspect_agent_aliases();
    let status = if aliases
        .iter()
        .any(|entry| entry.workspace_status == WorkspaceStatus::Blocked)
    {
        "repair_required"
    } else if aliases
        .iter()
        .any(|entry| entry.workspace_status == WorkspaceStatus::Unverified)
    {
        "incomplete"
    } else {
        "pass"
    };
    if json {
        let agents: Vec<_> = aliases
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "alias": entry.alias,
                    "escaped_alias": format!("{:?}", entry.alias),
                    "workspace": entry.workspace,
                    "workspace_status": entry.workspace_status,
                    "problem": entry.problem,
                    "portability": entry.portability,
                    "in_config_file": file_aliases.contains(entry.alias),
                    "env_vars": overrides_for(entry.alias),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status": status, "config": config_path, "agents": agents,
            }))?
        );
    } else {
        let status_text = match status {
            "repair_required" => mt("cli-agent-alias-check-repair-required", "repair required"),
            "incomplete" => mt(
                "cli-agent-alias-check-unverified",
                "workspace not yet verified",
            ),
            _ => mt("cli-agent-alias-check-passed", "passed"),
        };
        println!(
            "{}",
            mta(
                "cli-agent-alias-check-summary",
                &[("path", &display), ("status", &status_text)],
                &format!("Agent alias check for {display} ({status_text})"),
            )
        );
        for entry in aliases {
            let alias = format!("{:?}", entry.alias);
            #[allow(
                clippy::unnecessary_debug_formatting,
                reason = "Diagnostics must escape control characters and non-UTF-8 bytes in paths"
            )]
            let workspace = format!("{:?}", entry.workspace);
            println!("  {alias} -> {workspace}");
            let overrides = overrides_for(entry.alias);
            if !overrides.is_empty() {
                let variables = overrides.join(", ");
                println!(
                    "    {}",
                    mta(
                        "cli-agent-alias-check-env-source",
                        &[("variables", &variables)],
                        &format!("Service environment overrides: {variables}"),
                    )
                );
            }
            if entry.workspace_status == WorkspaceStatus::Unverified {
                println!(
                    "    {}",
                    mt(
                        "cli-agent-alias-check-workspace-absent",
                        "The workspace does not exist yet. ZeroClaw checks it when it opens or creates it."
                    )
                );
            }
            for message in entry.problem.iter().chain(entry.portability.iter()) {
                println!("    {message}");
            }
        }
        if status == "repair_required" {
            println!(
                "{}",
                mt(
                    "cli-agent-alias-check-recovery",
                    "See “Repairing legacy agent aliases” in the ZeroClaw guide. Stop the service and back up the install before editing aliases or moving workspaces.",
                )
            );
        }
    }
    Ok(match status {
        "pass" => 0,
        "repair_required" => 1,
        _ => 2,
    })
}

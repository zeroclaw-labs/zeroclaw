//! Local terminal only. Never send key material or diff contents through tracing.
use anyhow::{Result, ensure};
use dialoguer::{Confirm, Password};
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    time::Duration,
};
use zeroclaw_config::{policy::SecurityPolicy, schema::Config};
use zeroclaw_runtime::i18n::get_required_cli_string as text;
use zeroclaw_tools::identity_history as history;
use zeroize::Zeroizing;

#[derive(clap::Subcommand, Debug)]
pub(super) enum Action {
    /// Start capture. Keep the recovery key offline.
    Enable,
    /// Stop capture without stopping expiry.
    Disable,
    /// Show capture state and retained version metadata.
    List,
    /// Preview a version and ask before restoring it.
    Restore { version: u64 },
    /// Delete the history and disable capture for this workspace.
    Purge,
}

fn key() -> Result<Zeroizing<String>> {
    Ok(Zeroizing::new(
        Password::new()
            .with_prompt(text("cli-history-key"))
            .interact()?,
    ))
}

fn confirm(message: &str) -> Result<bool> {
    Ok(Confirm::new()
        .with_prompt(text(message))
        .default(false)
        .interact()?)
}

fn policy(config: &Config, agent: &str) -> Result<SecurityPolicy> {
    ensure!(
        config.agents.contains_key(agent)
            && config.degraded_security.is_empty()
            && config.degraded_sections.is_empty()
    );
    SecurityPolicy::for_agent(config, agent)
}

pub(super) async fn run(config: &Config, agent: &str, action: Action) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        anyhow::bail!(text("cli-history-terminal"));
    }
    Box::pin(run_inner(config, agent, action))
        .await
        .map_err(|_| anyhow::Error::msg(text("cli-history-error")))
}

async fn run_inner(config: &Config, agent: &str, action: Action) -> Result<()> {
    let p = policy(config, agent)?;
    match action {
        Action::Enable => {
            if history::status(&p)?.enrolled {
                history::enable(&p, &key()?)?;
            } else {
                let generated = history::generate_key();
                eprintln!("{}\n{}", text("cli-history-save"), generated.as_str());
                ensure!(*key()? == *generated, "recovery key mismatch");
                history::enable(&p, &generated)?;
            }
            eprintln!("{}", text("cli-history-enabled"));
        }
        Action::Disable => {
            history::disable(&p)?;
            eprintln!("{}", text("cli-history-disabled"));
        }
        Action::List => {
            let status = history::status(&p)?;
            eprintln!(
                "{}",
                if status.enabled {
                    text("cli-history-enabled")
                } else {
                    text("cli-history-disabled")
                }
            );
            for (id, name, time) in status.versions {
                let at = chrono::DateTime::from_timestamp(time, 0)
                    .ok_or_else(|| anyhow::Error::msg(text("cli-history-error")))?;
                eprintln!("{id}  {name}  {at}");
            }
        }
        Action::Purge => {
            if confirm("cli-history-purge")? {
                history::purge(&p)?;
                eprintln!("{}", text("cli-history-purged"));
            }
        }
        Action::Restore { version } => {
            let preview = history::preview(&p, version, &key()?)?;
            let (name, current, saved) = preview.comparison()?;
            let diff = similar::TextDiff::configure()
                .timeout(Duration::from_secs(1))
                .diff_lines(current, saved);
            eprintln!("{name}  #{version}");
            // Treat both texts as untrusted, including terminal control and
            // bidirectional formatting characters. Escape before displaying.
            let rendered = diff.unified_diff().to_string();
            for line in rendered.split_terminator('\n') {
                eprintln!("{}", line.escape_debug());
            }
            if confirm("cli-history-restore")? {
                // The prompt can stay open across a policy change.
                let fresh = Box::pin(Config::load_or_init()).await?;
                preview.restore(&policy(&fresh, agent)?)?;
                eprintln!("{}", text("cli-history-restored"));
            }
        }
    }
    Ok(())
}

// Independent of memory hygiene and capture state. Scan workspace hashes
// rather than live aliases so retired workspaces also age out.
pub(super) async fn maintain(data: PathBuf) -> ! {
    loop {
        let root = data.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || history::prune(&root)).await,
            Ok(Ok(()))
        ) {
            eprintln!("{}", text("cli-history-prune-error"));
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

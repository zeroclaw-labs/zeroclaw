pub use neuro_channels::orchestrator::*;
#[cfg(feature = "channel-matrix")]
pub mod matrix;
#[cfg(feature = "channel-telegram")]
pub mod telegram;
pub mod session_backend {
    pub use neuro_infra::session_backend::*;
}
pub mod session_sqlite {
    pub use neuro_infra::session_sqlite::*;
}

use crate::config::Config;
use anyhow::Result;
use neuro_runtime::i18n::get_required_cli_string;
use neuro_runtime::i18n::get_required_cli_string_with_args;

/// Print `@username` + `t.me` link for every enabled Telegram channel, asking
/// Telegram (`getMe`) with the live token — nothing is stored. Unreachable or
/// rejected bots are skipped silently; this is a convenience listing.
pub async fn print_telegram_links(config: &Config) {
    let Ok(http) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    else {
        return;
    };
    let mut aliases: Vec<_> = config
        .channels
        .telegram
        .iter()
        .filter(|(_, tg)| tg.enabled && !tg.bot_token.is_empty())
        .collect();
    aliases.sort_by(|a, b| a.0.cmp(b.0));
    for (alias, tg) in aliases {
        let url = format!(
            "{}/bot{}/getMe",
            tg.api_base_url.trim_end_matches('/'),
            tg.bot_token
        );
        let Ok(resp) = http.get(url).send().await else {
            continue;
        };
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            continue;
        };
        if let Some(username) = body["result"]["username"].as_str() {
            println!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-channels-telegram-link",
                    &[("alias", alias), ("username", username)]
                )
            );
        }
    }
}

pub async fn handle_command(command: crate::ChannelCommands, config: &Config) -> Result<()> {
    match command {
        crate::ChannelCommands::Start => {
            anyhow::bail!("Start must be handled in main.rs (requires async runtime)")
        }
        crate::ChannelCommands::Doctor => {
            anyhow::bail!("Doctor must be handled in main.rs (requires async runtime)")
        }
        crate::ChannelCommands::List => {
            println!("{}", get_required_cli_string("cli-channels-header"));
            println!("{}", get_required_cli_string("cli-channels-cli-always"));
            for entry in neuro_channels::listing::compiled_channels(&config.channels) {
                println!(
                    "  {} {}",
                    if entry.configured { "✅" } else { "❌" },
                    entry.name
                );
            }
            print_telegram_links(config).await;
            let uncompiled =
                neuro_channels::listing::configured_uncompiled_channels(&config.channels);
            if !uncompiled.is_empty() {
                println!();
                println!(
                    "{}",
                    get_required_cli_string("cli-channels-not-compiled-header")
                );
                for entry in &uncompiled {
                    println!(
                        "{}",
                        get_required_cli_string_with_args(
                            "cli-channels-not-compiled-entry",
                            &[("name", entry.name)]
                        )
                    );
                }
                println!("{}", get_required_cli_string("cli-channels-build-hint"));
            }
            // Notion is a top-level config section, not part of ChannelsConfig
            #[cfg(feature = "channel-notion")]
            {
                let notion_configured =
                    config.notion.enabled && !config.notion.database_id.trim().is_empty();
                println!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-channels-notion",
                        &[("status", if notion_configured { "✅" } else { "❌" })],
                    )
                );
            }
            println!();
            println!("{}", get_required_cli_string("cli-channels-start-hint"));
            println!("{}", get_required_cli_string("cli-channels-doctor-hint"));
            println!("{}", get_required_cli_string("cli-channels-configure-hint"));
            Ok(())
        }
        crate::ChannelCommands::Add {
            channel_type,
            config: _,
        } => {
            anyhow::bail!(
                "Channel type '{channel_type}' — use `neuro config set channels.{channel_type}.<alias>.<field>=<value>` to configure"
            );
        }
        crate::ChannelCommands::Remove { name } => {
            anyhow::bail!("Remove channel '{name}' — edit ~/.neuro/config.toml directly");
        }
        crate::ChannelCommands::BindTelegram { identity, alias } => {
            Box::pin(bind_telegram_identity(config, &identity, alias.as_deref())).await
        }
        crate::ChannelCommands::Send {
            message,
            channel_id,
            recipient,
        } => send_channel_message(config, &channel_id, &recipient, &message).await,
    }
}

//! Shared terminal flow. Quickstart stages the result in its form. The
//! standalone command saves once, after confirming the contact and agent.
use anyhow::{Result, ensure};
use dialoguer::{Confirm, Input, Select};
use std::io::IsTerminal;
use zeroclaw_channels::simplex::{
    managed,
    setup::{Invitation, configure_flux},
};
use zeroclaw_config::{
    multi_agent::{PeerGroupConfig, PeerUsername},
    presets::QuickstartPeerGroup,
    schema::Config,
    simplex::SimplexConfig,
};
use zeroclaw_runtime::i18n::{
    get_required_cli_string as tr, get_required_cli_string_with_args as args,
};

pub struct Pairing {
    pub settings: SimplexConfig,
    pub group: QuickstartPeerGroup,
}

fn available(config: &Config, alias: &str) -> Result<()> {
    let reference = format!("simplex.{alias}");
    zeroclaw_config::helpers::validate_alias_key(alias).map_err(anyhow::Error::msg)?;
    zeroclaw_config::helpers::validate_alias_key(&format!("simplex_{alias}_default"))
        .map_err(anyhow::Error::msg)?;
    ensure!(
        !config.channels.simplex.contains_key(alias)
            && !config
                .peer_groups
                .contains_key(&format!("simplex_{alias}_default"))
            && !config
                .peer_groups
                .values()
                .any(|g| g.channel.as_str() == "simplex" || g.channel.as_str() == reference)
            && config.agent_for_channel(&reference).is_none(),
        "{}",
        tr("cli-simplex-in-use")
    );
    Ok(())
}

fn confirm_flux() -> Result<bool> {
    Ok(Confirm::new()
        .wait_for_newline(true)
        .with_prompt(tr("cli-simplex-flux"))
        .default(false)
        .interact()?)
}

pub async fn pair(config: &Config, alias: &str) -> Result<Option<Pairing>> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        "{}",
        tr("cli-simplex-tty")
    );
    available(config, alias)?;
    let managed_cli = if managed::SUPPORTED {
        match Select::new()
            .with_prompt(tr("cli-simplex-mode"))
            .items(&[tr("cli-simplex-managed"), tr("cli-simplex-external")])
            .default(0)
            .interact_opt()?
        {
            Some(i) => i == 0,
            None => return Ok(None),
        }
    } else {
        false
    };
    let port = if managed_cli {
        if !Confirm::new()
            .wait_for_newline(true)
            .with_prompt(tr("cli-simplex-install"))
            .default(false)
            .interact()?
        {
            return Ok(None);
        }
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await?
            .local_addr()?
            .port()
    } else {
        Input::<u16>::new()
            .with_prompt(tr("cli-simplex-port"))
            .default(5225)
            .interact_text()?
    };
    let settings = SimplexConfig {
        enabled: true,
        websocket_url: format!("ws://127.0.0.1:{port}"),
        managed_cli,
        ..Default::default()
    };
    ensure!(
        !config
            .channels
            .simplex
            .values()
            .any(|other| reqwest::Url::parse(&other.websocket_url)
                .is_ok_and(|u| u.port_or_known_default() == Some(port))),
        "{}",
        tr("cli-simplex-in-use")
    );
    let _child = if managed_cli {
        eprintln!("{}", tr("cli-simplex-preparing"));
        Some(managed::start(&config.data_dir, alias, &settings, true).await?)
    } else {
        None
    };
    let mut invitation = Invitation::create(&settings, alias).await?;
    eprintln!("{}\n{}", tr("cli-simplex-scan"), invitation.qr());
    let contact = invitation.wait().await?;
    let id = contact.id.to_string();
    if !Confirm::new()
        .wait_for_newline(true)
        .with_prompt(args(
            "cli-simplex-allow",
            &[("name", &contact.name), ("id", &id)],
        ))
        .default(false)
        .interact()?
    {
        return Ok(None);
    }
    if confirm_flux()? {
        invitation.configure_flux().await?;
        eprintln!("{}", tr("cli-simplex-flux-ready"));
    }
    Ok(Some(Pairing {
        settings,
        group: QuickstartPeerGroup {
            name: format!("simplex_{alias}_default"),
            channel: format!("simplex.{alias}"),
            external_peers: vec![id],
            ignore: vec![],
        },
    }))
}

fn stage(cfg: &mut Config, agent: &str, alias: &str, paired: Pairing) -> Result<()> {
    available(cfg, alias)?;
    let owner = cfg
        .agents
        .get_mut(agent)
        .ok_or_else(|| anyhow::Error::msg(tr("cli-simplex-agent-needed")))?;
    let group = paired.group;
    owner.channels.push(group.channel.clone().into());
    cfg.channels.simplex.insert(alias.into(), paired.settings);
    cfg.peer_groups.insert(
        group.name,
        PeerGroupConfig {
            channel: group.channel.into(),
            external_peers: group.external_peers.into_iter().map(PeerUsername).collect(),
            ..Default::default()
        },
    );
    Ok(())
}

pub async fn run(config: &Config, alias: &str) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        "{}",
        tr("cli-simplex-tty")
    );
    if let Some(settings) = config.channels.simplex.get(alias) {
        if confirm_flux()? {
            let _child = if settings.managed_cli {
                Some(managed::start(&config.data_dir, alias, settings, false).await?)
            } else {
                None
            };
            configure_flux(settings, alias).await?;
            println!("{}", tr("cli-simplex-flux-ready"));
        }
        return Ok(());
    }
    let mut agents: Vec<_> = config
        .agents
        .iter()
        .filter(|(_, a)| a.enabled)
        .map(|(key, _)| key.clone())
        .collect();
    agents.sort();
    ensure!(!agents.is_empty(), "{}", tr("cli-simplex-agent-needed"));
    available(config, alias)?;
    let Some(i) = Select::new()
        .with_prompt(tr("cli-simplex-agent"))
        .items(&agents)
        .default(0)
        .interact_opt()?
    else {
        return Ok(());
    };
    let Some(paired) = pair(config, alias).await? else {
        return Ok(());
    };
    let mut updated = config.clone();
    stage(&mut updated, &agents[i], alias, paired)?;
    updated.validate()?;
    Box::pin(updated.save()).await?;
    println!("{}", tr("cli-simplex-saved"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quickstart_accepts_only_the_paired_transport_fields() {
        use zeroclaw_runtime::quickstart::{FieldSection, field_shape};

        let mut keys: Vec<_> = field_shape(FieldSection::Channel, "simplex")
            .into_iter()
            .map(|field| field.key)
            .collect();
        keys.sort();
        assert_eq!(keys, ["managed_cli", "websocket_url"]);
    }

    #[test]
    fn pairing_preserves_other_channels_and_rejects_existing_grants() {
        let mut config = Config::default();
        let mut owner = zeroclaw_config::schema::AliasedAgentConfig::default();
        owner.channels.push("telegram.home".into());
        config.agents.insert("primary".into(), owner);
        let pairing = Pairing {
            settings: SimplexConfig {
                enabled: true,
                websocket_url: "ws://127.0.0.1:5225".into(),
                ..Default::default()
            },
            group: QuickstartPeerGroup {
                name: "simplex_personal_default".into(),
                channel: "simplex.personal".into(),
                external_peers: vec!["12".into()],
                ignore: vec![],
            },
        };
        stage(&mut config, "primary", "personal", pairing).unwrap();
        assert_eq!(config.agent_for_channel("telegram.home"), Some("primary"));
        assert_eq!(
            config.agent_for_channel("simplex.personal"),
            Some("primary")
        );
        assert_eq!(
            config.peer_groups["simplex_personal_default"].external_peers[0].as_str(),
            "12"
        );
        assert!(available(&config, "personal").is_err());
        config.channels.simplex.clear();
        config.agents.clear();
        assert!(available(&config, "personal").is_err());
    }
}

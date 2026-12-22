//! One private, pinned SimpleX CLI per managed channel. Only interactive
//! provisioning may download software or initialize a new identity.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Child;
use zeroclaw_config::simplex::SimplexConfig;

pub const SUPPORTED: bool = cfg!(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "gnu"
));
const URL: &str = "https://github.com/simplex-chat/simplex-chat/releases/download/v7.1.6/simplex-chat-ubuntu-24_04-x86_64";
const SHA: &str = "2491c2062b0bc2e20642134d96cbaabd293ff75e0f353d9d3343679f259942ad";
const SIZE: u64 = 90_992_160;

fn folder(data: &Path, alias: &str) -> Result<PathBuf> {
    zeroclaw_config::helpers::validate_alias_key(alias).map_err(anyhow::Error::msg)?;
    Ok(data.join("simplex").join(alias))
}

async fn executable(data: &Path, provision: bool) -> Result<PathBuf> {
    let path = data.join("simplex-chat-7.1.6");
    if provision && !path.try_exists()? {
        let mut response = reqwest::Client::builder()
            .https_only(true)
            .timeout(Duration::from_secs(180))
            .build()?
            .get(URL)
            .send()
            .await?
            .error_for_status()?;
        let mut file = tempfile::NamedTempFile::new_in(data)?;
        let mut hash = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await? {
            size += chunk.len() as u64;
            ensure!(size <= SIZE, "simplex_invalid_download_size");
            hash.update(&chunk);
            file.write_all(&chunk)?;
        }
        ensure!(
            size == SIZE && hex::encode(hash.finalize()) == SHA,
            "simplex_invalid_download"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        file.persist_noclobber(&path)?;
    }
    let binary = path.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut file = std::fs::File::open(&binary)?;
        ensure!(
            file.metadata()?.len() == SIZE,
            "simplex_invalid_binary_size"
        );
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash)?;
        ensure!(
            hex::encode(hash.finalize()) == SHA,
            "simplex_invalid_binary"
        );
        Ok(())
    })
    .await??;
    Ok(path)
}

pub async fn start(
    data: &Path,
    alias: &str,
    settings: &SimplexConfig,
    provision: bool,
) -> Result<Child> {
    ensure!(SUPPORTED, "simplex_managed_platform_unsupported");
    let dir = folder(data, alias)?;
    let url = url::Url::parse(&settings.websocket_url)?;
    let port = url.port().context("simplex_missing_port")?;
    ensure!(
        settings.websocket_url == format!("ws://127.0.0.1:{port}") && port >= 1024,
        "simplex_invalid_managed_endpoint"
    );
    let addr = (std::net::Ipv4Addr::LOCALHOST, port);
    let reservation = tokio::net::TcpListener::bind(addr)
        .await
        .context("simplex_port_busy")?;
    if provision {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
    }
    let chat = dir.join("agent_chat.db").is_file();
    let agent = dir.join("agent_agent.db").is_file();
    ensure!(
        (chat && agent) || (provision && !chat && !agent),
        "simplex_missing_identity"
    );
    let binary = executable(data, provision).await?.canonicalize()?;
    let mut command = tokio::process::Command::new(binary);
    command
        .current_dir(&dir)
        .env_clear()
        .args(["-d", "agent", "-p", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if !chat {
        command.args(["--create-bot-display-name", "ZeroClaw"]);
    }
    drop(reservation);
    let mut child = command.spawn()?;
    for _ in 0..150 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        ensure!(child.try_wait()?.is_none(), "simplex_cli_exited");
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return Ok(child);
        }
    }
    anyhow::bail!("simplex_start_timeout")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_profiles_are_scoped_to_a_single_alias() {
        for alias in ["", "..", "../other", "a/b", "/etc", "a.b"] {
            assert!(folder(Path::new("data"), alias).is_err());
        }
        assert_eq!(
            folder(Path::new("data"), "home_2").unwrap(),
            Path::new("data/simplex/home_2")
        );
    }
}

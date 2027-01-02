//! Explicit setup only. File invitations never supply addresses to this list.
use super::cli::Cli;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

// Public server identities from the same release as managed.rs. Update together.
// https://github.com/simplex-chat/simplex-chat/blob/v7.1.6/src/Simplex/Chat/Operators/Presets.hs#L118-L128
pub(super) const PRESETS: [&str; 6] = [
    "xftp://92Sctlc09vHl_nAqF2min88zKyjdYJ9mgxRCJns5K2U=@xftp1.simplexonflux.com,apl3pumq3emwqtrztykyyoomdx4dg6ysql5zek2bi3rgznz7ai3odkid.onion",
    "xftp://YBXy4f5zU1CEhnbbCzVWTNVNsaETcAGmYqGNxHntiE8=@xftp2.simplexonflux.com,c5jjecisncnngysah3cz2mppediutfelco4asx65mi75d44njvua3xid.onion",
    "xftp://ARQO74ZSvv2OrulRF3CdgwPz_AMy27r0phtLSq5b664=@xftp3.simplexonflux.com,dc4mohiubvbnsdfqqn7xhlhpqs5u4tjzp7xpz6v6corwvzvqjtaqqiqd.onion",
    "xftp://ub2jmAa9U0uQCy90O-fSUNaYCj6sdhl49Jh3VpNXP58=@xftp4.simplexonflux.com,4qq5pzier3i4yhpuhcrhfbl6j25udc4czoyascrj4yswhodhfwev3nyd.onion",
    "xftp://Rh19D5e4Eez37DEE9hAlXDB3gZa1BdFYJTPgJWPO9OI=@xftp5.simplexonflux.com,q7itltdn32hjmgcqwhow4tay5ijetng3ur32bolssw32fvc5jrwvozad.onion",
    "xftp://0AznwoyfX8Od9T_acp1QeeKtxUi676IBIiQjXVwbdyU=@xftp6.simplexonflux.com,upvzf23ou6nrmaf3qgnhd6cn3d74tvivlmz3p7wdfwq6fhthjrjiiqid.onion",
];

// SimpleX checks incoming replicas against known servers, including disabled
// entries. Leave them disabled for uploads and preserve all existing choices.
fn add_missing(groups: &mut [Value]) -> Result<bool> {
    let mut custom = None;
    let mut missing = PRESETS.to_vec();
    for (i, group) in groups.iter().enumerate() {
        if group["operator"].is_null() {
            ensure!(
                custom.replace(i).is_none(),
                "simplex_ambiguous_custom_servers"
            );
        }
        for entry in group["xftpServers"]
            .as_array()
            .context("simplex_invalid_servers")?
        {
            let uri = entry["server"].as_str().context("simplex_invalid_server")?;
            ensure!(entry["deleted"] == false, "simplex_pending_server_deletion");
            missing.retain(|candidate| *candidate != uri);
        }
    }
    if missing.is_empty() {
        return Ok(false);
    }
    let index = custom.context("simplex_missing_custom_servers")?;
    let servers = groups[index]["xftpServers"]
        .as_array_mut()
        .context("simplex_invalid_servers")?;
    servers.extend(missing.into_iter().map(|uri| {
        json!({
            "server":uri, "preset":false, "enabled":false, "roles":{}, "deleted":false
        })
    }));
    Ok(true)
}

async fn read(cli: &mut Cli, user: u64) -> Result<Vec<Value>> {
    let mut response = cli.command(&format!("/_servers {user}")).await?;
    ensure!(
        response["type"] == "userServers" && response["user"]["userId"] == user,
        "simplex_invalid_servers"
    );
    serde_json::from_value(response["userServers"].take()).context("simplex_invalid_servers")
}

pub(super) async fn configure(cli: &mut Cli, user: u64) -> Result<()> {
    let current = read(cli, user).await?;
    let mut updated = current.clone();
    if !add_missing(&mut updated)? {
        return Ok(());
    }
    let request = format!("{user} {}", serde_json::to_string(&updated)?);
    let validation = cli
        .command(&format!("/_validate_servers {request}"))
        .await?;
    ensure!(
        validation["type"] == "userServersValidation"
            && validation["user"]["userId"] == user
            && validation["serverErrors"]
                .as_array()
                .is_some_and(Vec::is_empty)
            && validation["serverWarnings"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "simplex_relay_validation_failed"
    );
    // The API replaces the full list. Refuse to replay a stale snapshot.
    ensure!(
        read(cli, user).await? == current,
        "simplex_server_list_changed"
    );
    let reply = cli.command(&format!("/_servers {request}")).await?;
    ensure!(
        reply["type"] == "cmdOk" && !add_missing(&mut read(cli, user).await?)?,
        "simplex_relays_not_confirmed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_only_missing_pinned_download_relays_and_preserves_existing_servers() {
        let mut groups = vec![
            json!({"operator":{"enabled":true},"xftpServers":[{"server":PRESETS[0],"enabled":true,"deleted":false}]}),
            json!({"smpServers":[{"server":"existing"}],"chatRelays":[],"xftpServers":[
                {"server":"xftp://example.invalid","enabled":true,"deleted":false}
            ]}),
        ];
        let initial = groups.clone();
        assert!(add_missing(&mut groups).unwrap());
        assert_eq!(groups[0], initial[0]);
        assert_eq!(groups[1]["smpServers"], initial[1]["smpServers"]);
        assert_eq!(groups[1]["xftpServers"][0], initial[1]["xftpServers"][0]);
        let added = &groups[1]["xftpServers"].as_array().unwrap()[1..];
        assert_eq!(added.len(), 5);
        for (entry, uri) in added.iter().zip(&PRESETS[1..]) {
            assert_eq!(entry["server"], *uri);
            assert_eq!(entry["enabled"], false);
            assert_eq!(entry["preset"], false);
        }
        assert!(!add_missing(&mut groups).unwrap());
    }

    #[test]
    fn refuses_missing_or_ambiguous_custom_groups_and_pending_removals() {
        let custom = json!({"xftpServers":[]});
        assert!(add_missing(&mut []).is_err());
        assert!(add_missing(&mut [custom.clone(), custom]).is_err());
        assert!(
            add_missing(&mut [json!({"xftpServers":[{"server":PRESETS[0],"deleted":true}]})])
                .is_err()
        );
    }

    #[tokio::test]
    async fn invalid_or_stale_relay_lists_are_never_written() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        for reject in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let settings = zeroclaw_config::simplex::SimplexConfig {
                enabled: true,
                websocket_url: format!("ws://{}", listener.local_addr().unwrap()), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
                ..Default::default()
            };
            let server = zeroclaw_spawn::spawn!(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut reads = 0;
                while let Some(Ok(Message::Text(frame))) = ws.next().await {
                    let request: Value = serde_json::from_str(&frame).unwrap();
                    let command = request["cmd"].as_str().unwrap();
                    let response = if command == "/_servers 7" {
                        reads += 1;
                        assert!(reads <= 2);
                        json!({"type":"userServers","user":{"userId":7},"userServers":[{"xftpServers":[],"revision":reads}]})
                    } else {
                        assert!(command.starts_with("/_validate_servers 7 "));
                        json!({"type":"userServersValidation","user":{"userId":7},"serverErrors":if reject{json!([{}])}else{json!([])},"serverWarnings":[]})
                    };
                    ws.send(Message::Text(
                        json!({"corrId":request["corrId"],"resp":response})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                reads
            });
            let mut cli = Cli::connect(&settings, "phone").await.unwrap();
            let error = configure(&mut cli, 7).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                if reject {
                    "simplex_relay_validation_failed"
                } else {
                    "simplex_server_list_changed"
                }
            );
            drop(cli);
            assert_eq!(server.await.unwrap(), if reject { 1 } else { 2 });
        }
    }
}

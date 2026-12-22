//! Pair a dedicated SimpleX identity. The invitation's connection ID, never
//! the arrival order or display name, identifies the prospective peer.
use super::cli::Cli;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::time::Duration;
use zeroclaw_config::simplex::SimplexConfig;

pub struct Invitation {
    cli: Cli,
    user: u64,
    connection: u64,
    qr: String,
}

pub struct Contact {
    pub id: u64,
    pub name: String,
}

fn positive(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .filter(|id| *id > 0)
        .context("simplex_invalid_pairing_id")
}

fn matched_contact(reply: &Value, connection: u64) -> Result<Option<Contact>> {
    ensure!(reply["type"] == "contactsList", "simplex_contacts_failed");
    let contacts = reply["contacts"]
        .as_array()
        .context("simplex_invalid_contacts")?;
    let mut matches = contacts
        .iter()
        .filter(|c| c["activeConn"]["connId"].as_u64() == Some(connection));
    let Some(c) = matches.next() else {
        return Ok(None);
    };
    ensure!(matches.next().is_none(), "simplex_ambiguous_pairing");
    if c["activeConn"]["connStatus"]["type"] != "ready" {
        return Ok(None);
    }
    Ok(Some(Contact {
        id: positive(&c["contactId"])?,
        // A remote profile is untrusted terminal input.
        name: c["localDisplayName"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(64)
            .flat_map(char::escape_default)
            .collect(),
    }))
}

impl Invitation {
    pub async fn create(settings: &SimplexConfig, alias: &str) -> Result<Self> {
        let mut cli = Cli::connect(settings, alias).await?;
        let active = cli.command("/u").await?;
        let user = positive(&active["user"]["userId"])?;
        let invitation = cli.command(&format!("/_connect {user}")).await?;
        ensure!(
            invitation["type"] == "invitation",
            "simplex_invitation_failed"
        );
        let connection = positive(&invitation["connection"]["pccConnId"])?;
        let link = invitation["connLinkInvitation"]["connShortLink"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("simplex_short_link_missing")?;
        let qr = qrcode::QrCode::new(link.as_bytes())?
            .render::<qrcode::render::unicode::Dense1x2>()
            .dark_color(qrcode::render::unicode::Dense1x2::Light)
            .light_color(qrcode::render::unicode::Dense1x2::Dark)
            .build();
        Ok(Self {
            cli,
            user,
            connection,
            qr,
        })
    }

    pub fn qr(&self) -> &str {
        &self.qr
    }

    /// Use the same CLI connection and account that issued the invitation.
    pub async fn configure_flux(&mut self) -> Result<()> {
        super::flux::configure(&mut self.cli, self.user).await
    }

    pub async fn wait(&mut self) -> Result<Contact> {
        tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                let reply = self
                    .cli
                    .command(&format!("/_contacts {}", self.user))
                    .await?;
                if let Some(contact) = matched_contact(&reply, self.connection)? {
                    return Ok(contact);
                }
                // Drain asynchronous frames while waiting, without letting
                // unrelated events increase the polling rate.
                let delay = tokio::time::sleep(Duration::from_secs(1));
                tokio::pin!(delay);
                loop {
                    tokio::select! {
                        _ = &mut delay => break,
                        event = self.cli.next_event() => { event?; }
                    }
                }
            }
        })
        .await
        .context("simplex_pairing_timeout")?
    }
}

/// Only call after the operator explicitly approves Flux download access.
pub async fn configure_flux(settings: &SimplexConfig, alias: &str) -> Result<()> {
    let mut cli = Cli::connect(settings, alias).await?;
    let active = cli.command("/u").await?;
    ensure!(
        active["type"] == "activeUser",
        "simplex_active_user_missing"
    );
    super::flux::configure(&mut cli, positive(&active["user"]["userId"])?).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn invitation_tracks_the_selected_users_connection_over_one_socket() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = SimplexConfig {
            enabled: true,
            websocket_url: format!("ws://{}", listener.local_addr().unwrap()), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            ..Default::default()
        };
        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for (cmd, response) in [
                ("/u", json!({"type":"activeUser","user":{"userId":7}})),
                (
                    "/_connect 7",
                    json!({"type":"invitation","connection":{"pccConnId":9},"connLinkInvitation":{"connShortLink":"https://example.invalid/pair"}}),
                ),
                (
                    "/_contacts 7",
                    json!({"type":"contactsList","contacts":[
                        {"contactId":5,"activeConn":{"connId":1,"connStatus":{"type":"ready"}}},
                        {"contactId":42,"activeConn":{"connId":9,"connStatus":{"type":"ready"}}}
                    ]}),
                ),
            ] {
                let request: Value =
                    serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert_eq!(request["cmd"], cmd);
                ws.send(Message::Text(
                    json!({"corrId":request["corrId"],"resp":response})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        });
        let mut invitation = Invitation::create(&settings, "phone").await.unwrap();
        assert!(!invitation.qr().contains("example.invalid"));
        assert_eq!(invitation.wait().await.unwrap().id, 42);
        server.await.unwrap();
    }

    #[test]
    fn binds_only_the_ready_invitation_and_escapes_terminal_input() {
        let mut r = json!({"type":"contactsList","contacts":[
            {"contactId":7,"activeConn":{"connId":1,"connStatus":{"type":"ready"}}},
            {"contactId":9,"localDisplayName":"a\u{1b}[1m","activeConn":{"connId":2,"connStatus":{"type":"pending"}}}
        ]});
        assert!(matched_contact(&r, 2).unwrap().is_none());
        r["contacts"][1]["activeConn"]["connStatus"]["type"] = json!("ready");
        let c = matched_contact(&r, 2).unwrap().unwrap();
        assert_eq!(c.id, 9);
        assert!(!c.name.contains('\u{1b}'));
        r["contacts"][0]["activeConn"]["connId"] = json!(2);
        assert!(matched_contact(&r, 2).is_err());
        r["contacts"][0]["activeConn"]["connId"] = json!(1);
        r["contacts"][1]["contactId"] = json!("*");
        assert!(matched_contact(&r, 2).is_err());
    }
}

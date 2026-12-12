//! Native transport for the official SimpleX CLI's local command socket.
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::{MAX_FRAME, RPC_TIMEOUT};

pub(super) struct Cli(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Cli {
    pub(super) async fn register_bot_menu(&mut self, expected: &[Value]) -> Result<()> {
        fn matches(profile: &Value, expected: &[Value]) -> bool {
            profile["peerType"] == "bot"
                && profile["preferences"]["commands"]
                    .as_array()
                    .is_some_and(|actual| {
                        actual.len() == expected.len()
                            && actual.iter().zip(expected).all(|(actual, expected)| {
                                actual["type"] == expected["type"]
                                    && actual["keyword"] == expected["keyword"]
                                    && actual["label"] == expected["label"]
                                    && actual["params"].is_null()
                            })
                    })
        }
        let profile = self.command("/p").await?;
        ensure!(
            profile["type"] == "userProfile",
            "simplex_bot_profile_unavailable"
        );
        if matches(&profile["profile"], expected) {
            return Ok(());
        }
        let mut entries = Vec::with_capacity(expected.len());
        for command in expected {
            let label = command["label"]
                .as_str()
                .context("simplex_bot_label_missing")?;
            let keyword = command["keyword"]
                .as_str()
                .context("simplex_bot_command_missing")?;
            ensure!(
                !label.is_empty()
                    && !label.contains('\\')
                    && !label.contains('\'')
                    && !label.chars().any(char::is_control),
                "simplex_invalid_bot_label"
            );
            ensure!(
                !keyword.is_empty()
                    && keyword
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
                "simplex_invalid_bot_command"
            );
            entries.push(format!("'{label}':{keyword}"));
        }
        self.command(&format!("/set bot commands {}", entries.join(",")))
            .await?;
        let profile = self.command("/p").await?;
        ensure!(
            matches(&profile["profile"], expected),
            "simplex_bot_menu_not_confirmed"
        );
        Ok(())
    }

    pub(super) async fn connect(
        settings: &zeroclaw_config::simplex::SimplexConfig,
        alias: &str,
    ) -> Result<Self> {
        ensure!(settings.enabled, "simplex_disabled");
        settings.validate(alias)?;
        let limit = MAX_FRAME as usize;
        let config = WebSocketConfig::default()
            .max_message_size(Some(limit))
            .max_frame_size(Some(limit));
        let (socket, _) = tokio::time::timeout(
            RPC_TIMEOUT,
            connect_async_with_config(settings.websocket_url.as_str(), Some(config), false),
        )
        .await
        .context("simplex_cli_connect_timeout")?
        .map_err(|_| anyhow::Error::msg("simplex_cli_connect_failed"))?;
        Ok(Self(socket))
    }

    pub(super) async fn next_event(&mut self) -> Result<Value> {
        while let Some(message) = self.0.next().await {
            match message.map_err(|_| anyhow::Error::msg("simplex_cli_read_failed"))? {
                Message::Text(text) => {
                    let frame: Value = serde_json::from_str(&text)
                        .map_err(|_| anyhow::Error::msg("simplex_cli_invalid_json"))?;
                    if frame["corrId"].is_null() {
                        return frame
                            .get("resp")
                            .cloned()
                            .context("simplex_cli_invalid_response");
                    }
                }
                Message::Ping(_) => self
                    .0
                    .flush()
                    .await
                    .map_err(|_| anyhow::Error::msg("simplex_cli_send_failed"))?,
                Message::Close(_) => break,
                Message::Binary(_) => anyhow::bail!("simplex_cli_unexpected_binary"),
                _ => {}
            }
        }
        anyhow::bail!("simplex_cli_disconnected")
    }

    /// A short-lived command connection has no subscriber. Unsolicited events
    /// belong to the listener and must never be mistaken for acknowledgements.
    pub(super) async fn command(&mut self, command: &str) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        let frame = json!({"corrId": id, "cmd": command}).to_string();
        ensure!(
            frame.len() <= MAX_FRAME as usize,
            "simplex_cli_command_too_large"
        );
        tokio::time::timeout(RPC_TIMEOUT, async {
            self.0
                .send(Message::Text(frame.into()))
                .await
                .map_err(|_| anyhow::Error::msg("simplex_cli_send_failed"))?;
            while let Some(message) = self.0.next().await {
                match message.map_err(|_| anyhow::Error::msg("simplex_cli_read_failed"))? {
                    Message::Text(text) => {
                        let response: Value = serde_json::from_str(&text)
                            .map_err(|_| anyhow::Error::msg("simplex_cli_invalid_json"))?;
                        if response["corrId"].as_str() != Some(id.as_str()) {
                            continue;
                        }
                        let reply = response
                            .get("resp")
                            .filter(|r| r["type"].is_string())
                            .context("simplex_cli_invalid_response")?;
                        ensure!(
                            !matches!(reply["type"].as_str(), Some("chatCmdError" | "chatError")),
                            "simplex_cli_command_rejected"
                        );
                        return Ok(reply.clone());
                    }
                    Message::Ping(_) => self
                        .0
                        .flush()
                        .await
                        .map_err(|_| anyhow::Error::msg("simplex_cli_send_failed"))?,
                    Message::Close(_) => break,
                    Message::Binary(_) => anyhow::bail!("simplex_cli_unexpected_binary"),
                    _ => {}
                }
            }
            anyhow::bail!("simplex_cli_closed_before_reply")
        })
        .await
        .context("simplex_cli_command_timeout")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn matching_bot_menu_is_not_rewritten_on_reconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = zeroclaw_config::simplex::SimplexConfig {
            enabled: true,
            // This mock listens only on loopback and does not serve TLS.
            websocket_url: format!("ws://{}", listener.local_addr().unwrap()), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            ..Default::default()
        };
        let expected = super::super::simplex_bot_commands();
        assert_eq!(expected.len(), 7);
        let menu = expected.clone();
        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let frame: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(frame["cmd"], "/p");
            socket.send(Message::Text(json!({"corrId":frame["corrId"],"resp":{
                "type":"userProfile","profile":{"peerType":"bot","preferences":{"commands":menu,"voice":{"allow":"yes"}}}
            }}).to_string().into())).await.unwrap();
            // The next frame must be the connection closing, not a profile write.
            assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut cli = Cli::connect(&settings, "test").await.unwrap();
            cli.register_bot_menu(&expected).await.unwrap();
            drop(cli);
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cli_correlates_reply_and_rejects_explicit_command_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for response in ["activeUser", "chatCmdError"] {
                let Message::Text(frame) = socket.next().await.unwrap().unwrap() else {
                    panic!("expected CLI command frame");
                };
                let command: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(command["cmd"], "/u");
                socket.send(Message::Ping(vec![1].into())).await.unwrap();
                for frame in [
                    json!({"resp": {"type":"newChatItems"}}),
                    json!({"corrId":"other","resp":{"type":"chatCmdError"}}),
                    json!({"corrId":command["corrId"],"resp":{"type":response}}),
                ] {
                    socket
                        .send(Message::Text(frame.to_string().into()))
                        .await
                        .unwrap();
                }
                assert!(matches!(
                    socket.next().await.unwrap().unwrap(),
                    Message::Pong(_)
                ));
            }
        });
        let settings = zeroclaw_config::simplex::SimplexConfig {
            enabled: true,
            websocket_url: format!("ws://{address}"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            ..Default::default()
        };
        let mut cli = Cli::connect(&settings, "test").await.unwrap();
        assert_eq!(cli.command("/u").await.unwrap()["type"], "activeUser");
        assert_eq!(
            cli.command("/u").await.unwrap_err().to_string(),
            "simplex_cli_command_rejected"
        );
        server.await.unwrap();
    }
}

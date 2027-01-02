//! Native transport for the official SimpleX CLI's local command socket.
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use super::{MAX_FRAME, RPC_TIMEOUT};

const MAX_IN_FLIGHT: usize = 32;

struct Request {
    id: String,
    frame: String,
    reply: oneshot::Sender<Result<Value>>,
}

pub(super) struct Cli {
    commands: mpsc::Sender<Request>,
    events: Option<mpsc::Receiver<Result<Value>>>,
}

/// Only the listener owns the event stream. Its command route cannot keep a
/// disconnected listener alive or route a request to a changed CLI endpoint.
pub(super) struct Route {
    endpoint: String,
    commands: mpsc::WeakSender<Request>,
}

impl Route {
    pub(super) fn client(&self, endpoint: &str) -> Result<Option<Cli>> {
        let Some(commands) = self.commands.upgrade() else {
            return Ok(None);
        };
        if commands.is_closed() {
            return Ok(None);
        }
        ensure!(self.endpoint == endpoint, "simplex_cli_endpoint_changed");
        Ok(Some(Cli {
            commands,
            events: None,
        }))
    }
}

impl Cli {
    async fn bot_files_allow(&mut self) -> Result<Option<String>> {
        let response = self.command("/p").await?;
        ensure!(
            response["type"] == "userProfile" && response["profile"]["peerType"] == "bot",
            "simplex_bot_profile_unavailable"
        );
        Ok(response["profile"]["preferences"]["files"]["allow"]
            .as_str()
            .map(str::to_owned))
    }

    pub(super) async fn sync_bot_files(&mut self, enabled: bool) -> Result<()> {
        let allow = if enabled { "yes" } else { "no" };
        if self.bot_files_allow().await?.as_deref() != Some(allow) {
            self.command(&format!("/set files {allow}")).await?;
            ensure!(
                self.bot_files_allow().await?.as_deref() == Some(allow),
                "simplex_bot_files_not_confirmed"
            );
        }
        Ok(())
    }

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
        let (commands, requests) = mpsc::channel(16);
        let (events, receiver) = mpsc::channel(16);
        zeroclaw_spawn::spawn!(async move {
            if let Err(error) = Self::serve(socket, requests, &events).await {
                let _ = events.try_send(Err(error));
            }
        });
        Ok(Self {
            commands,
            events: Some(receiver),
        })
    }

    pub(super) fn route(&self, endpoint: String) -> Route {
        Route {
            endpoint,
            commands: self.commands.downgrade(),
        }
    }

    /// Every WebSocket client consumes from the same SimpleX output queue.
    /// Route unsolicited frames and correlated replies on one socket so a
    /// profile read or outgoing message cannot steal a call or file event.
    async fn serve(
        mut socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
        mut requests: mpsc::Receiver<Request>,
        events: &mpsc::Sender<Result<Value>>,
    ) -> Result<()> {
        let mut pending =
            std::collections::HashMap::<String, oneshot::Sender<Result<Value>>>::new();
        loop {
            tokio::select! {
                () = events.closed() => return Ok(()),
                request = requests.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    if request.reply.is_closed() {
                        continue;
                    }
                    pending.retain(|_, reply| !reply.is_closed());
                    if pending.len() >= MAX_IN_FLIGHT {
                        let _ = request.reply.send(Err(anyhow::Error::msg("simplex_cli_too_many_requests")));
                        continue;
                    }
                    tokio::time::timeout(RPC_TIMEOUT, socket.send(Message::Text(request.frame.into())))
                        .await.context("simplex_cli_send_timeout")?
                        .map_err(|_| anyhow::Error::msg("simplex_cli_send_failed"))?;
                    pending.insert(request.id, request.reply);
                }
                frame = socket.next() => match frame.context("simplex_cli_disconnected")?.map_err(|_| anyhow::Error::msg("simplex_cli_read_failed"))? {
                    Message::Text(text) => {
                        let mut frame: Value = serde_json::from_str(&text).map_err(|_| anyhow::Error::msg("simplex_cli_invalid_json"))?;
                        if frame["corrId"].is_null() {
                            let event = frame.get_mut("resp").context("simplex_cli_invalid_response")?.take();
                            // Never block the reader behind an event whose handler needs a reply.
                            events.try_send(Ok(event)).map_err(|_| anyhow::Error::msg("simplex_cli_event_overflow"))?;
                        } else if let Some(reply) = frame["corrId"].as_str().and_then(|id| pending.remove(id)) {
                            let _ = reply.send(Ok(frame["resp"].take()));
                        }
                    }
                    Message::Ping(_) => socket.flush().await.map_err(|_| anyhow::Error::msg("simplex_cli_send_failed"))?,
                    Message::Close(_) => anyhow::bail!("simplex_cli_disconnected"),
                    Message::Binary(_) => anyhow::bail!("simplex_cli_unexpected_binary"),
                    _ => {}
                }
            }
        }
    }

    pub(super) async fn next_event(&mut self) -> Result<Value> {
        self.events
            .as_mut()
            .context("simplex_cli_not_listener")?
            .recv()
            .await
            .context("simplex_cli_disconnected")?
    }

    pub(super) async fn command(&mut self, command: &str) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        let frame = json!({"corrId": id, "cmd": command}).to_string();
        ensure!(
            frame.len() <= MAX_FRAME as usize,
            "simplex_cli_command_too_large"
        );
        let (reply, response) = oneshot::channel();
        let value = tokio::time::timeout(RPC_TIMEOUT, async {
            self.commands
                .send(Request { id, frame, reply })
                .await
                .map_err(|_| anyhow::Error::msg("simplex_cli_disconnected"))?;
            response.await.context("simplex_cli_closed_before_reply")?
        })
        .await
        .context("simplex_cli_command_timeout")??;
        ensure!(value["type"].is_string(), "simplex_cli_invalid_response");
        ensure!(
            !matches!(value["type"].as_str(), Some("chatCmdError" | "chatError")),
            "simplex_cli_command_rejected"
        );
        Ok(value)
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
    async fn shared_socket_routes_reordered_replies_and_expires_with_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = zeroclaw_config::simplex::SimplexConfig {
            enabled: true,
            // The test server is bound to loopback only.
            websocket_url: format!("ws://{}", listener.local_addr().unwrap()), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            ..Default::default()
        };
        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut commands = Vec::new();
            for _ in 0..2 {
                let frame = socket.next().await.unwrap().unwrap();
                commands.push(serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap());
            }
            socket
                .send(Message::Text(
                    json!({"resp":{"type":"callInvitation"}}).to_string().into(),
                ))
                .await
                .unwrap();
            for command in commands.into_iter().rev() {
                socket
                    .send(Message::Text(
                        json!({"corrId":command["corrId"],"resp":{"type":command["cmd"]}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut events = Cli::connect(&settings, "test").await.unwrap();
            let route = events.route(settings.websocket_url.clone());
            assert!(route.client("changed").is_err());
            let client = || route.client(&settings.websocket_url).unwrap().unwrap();
            let (mut first, mut second) = (client(), client());
            let (one, two, event) = tokio::join!(
                first.command("/p"),
                second.command("/u"),
                events.next_event()
            );
            assert_eq!(one.unwrap()["type"], "/p");
            assert_eq!(two.unwrap()["type"], "/u");
            assert_eq!(event.unwrap()["type"], "callInvitation");
            drop(events);
            server.await.unwrap();
            assert!(route.client(&settings.websocket_url).unwrap().is_none());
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
        assert_eq!(cli.next_event().await.unwrap()["type"], "newChatItems");
        assert_eq!(
            cli.command("/u").await.unwrap_err().to_string(),
            "simplex_cli_command_rejected"
        );
        server.await.unwrap();
    }
}

use std::collections::HashSet;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::json;

use super::{SimplexChannel, cli::Cli, simplex_progress};

const MAX_RECOVERY_CHATS: usize = 20;
const MAX_RECOVERY_ITEMS_PER_CHAT: usize = 20;
const MAX_RECOVERY_ITEMS: usize = 64;

struct LiveOrphan {
    contact: String,
    item_id: u64,
    text: String,
}

/// Settle live messages left by an interrupted process after reconnecting to
/// the CLI. Discovery is bounded and metadata-only. Each external effect then
/// rechecks the numeric scope and the current live-config grant.
pub(super) async fn recover(channel: &SimplexChannel, cli: &mut Cli) -> Result<()> {
    let now = Utc::now().timestamp_millis();
    let active = cli.command("/u").await?;
    if active["type"].as_str() != Some("activeUser") {
        return Ok(());
    }
    let Some(user_id) = active["user"]["userId"].as_u64().filter(|id| *id > 0) else {
        return Ok(());
    };

    let chats = cli
        .command(&format!("/_get chats {user_id} count={MAX_RECOVERY_CHATS}"))
        .await?;
    let mut seen = HashSet::new();
    let mut orphans = Vec::new();

    'chats: for chat in chats["chats"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_RECOVERY_CHATS)
    {
        if chat["chatInfo"]["type"].as_str() != Some("direct") {
            continue;
        }
        let Some(contact_id) = chat["chatInfo"]["contact"]["contactId"]
            .as_u64()
            .filter(|id| *id > 0)
        else {
            continue;
        };
        let contact = contact_id.to_string();
        let history = cli
            .command(&format!(
                "/_get chat @{contact} count={MAX_RECOVERY_ITEMS_PER_CHAT}"
            ))
            .await?;
        let Some(items) = history["chat"]["chatItems"].as_array() else {
            continue;
        };
        let start = items.len().saturating_sub(MAX_RECOVERY_ITEMS_PER_CHAT);
        for item in &items[start..] {
            if orphans.len() >= MAX_RECOVERY_ITEMS {
                break 'chats;
            }
            let Some(item_id) = item["meta"]["itemId"].as_u64().filter(|id| *id > 0) else {
                continue;
            };
            if item["chatDir"]["type"].as_str() != Some("directSnd")
                || item["meta"]["itemLive"].as_bool() != Some(true)
                || item["content"]["type"].as_str() != Some("sndMsgContent")
                || item["content"]["msgContent"]["type"].as_str() != Some("text")
            {
                continue;
            }
            let Some(created_at) = item["meta"]["createdAt"]
                .as_str()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            else {
                continue;
            };
            if created_at.timestamp_millis() > now {
                continue;
            }
            let Some(text) = item["content"]["msgContent"]["text"].as_str() else {
                continue;
            };
            if !seen.insert((contact_id, item_id)) {
                continue;
            }
            orphans.push(LiveOrphan {
                contact: contact.clone(),
                item_id,
                text: text.to_owned(),
            });
        }
    }

    let interrupted = simplex_progress("interrupted");
    let placeholders = [
        simplex_progress("processing"),
        simplex_progress("thinking"),
        simplex_progress("working"),
    ];
    for orphan in orphans {
        let placeholder = placeholders.contains(&orphan.text);
        let command = if placeholder {
            format!(
                "/_delete item @{} {} broadcast",
                orphan.contact, orphan.item_id
            )
        } else {
            // The CLI already returned SimpleX-formatted text. Preserve those
            // exact bytes; rendering again would interpret the rendered syntax
            // as Markdown.
            let body = json!({
                "msgContent":{
                    "type":"text",
                    "text":format!("{}\n\n{interrupted}", orphan.text),
                },
                "mentions":{},
            });
            format!(
                "/_update item @{} {} json {body}",
                orphan.contact, orphan.item_id
            )
        };

        let Ok(contact_id) = orphan.contact.parse::<u64>() else {
            continue;
        };
        if contact_id == 0 || orphan.item_id == 0 || !channel.allowed(&orphan.contact, false) {
            continue;
        }
        let owned = channel.inner.native_live.lock().values().any(|draft| {
            // A concurrent edit may have created an item whose ID isn't known yet.
            match draft.try_lock() {
                Ok(draft) => draft.owns(&orphan.contact, orphan.item_id),
                Err(_) => true,
            }
        });
        if owned {
            continue;
        }
        if let Err(error) = cli.command(&command).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(json!({"error": error.to_string()})),
                "SimpleX interrupted reply could not be recovered"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;
    use zeroclaw_config::{
        live::LiveConfig,
        multi_agent::{PeerGroupConfig, PeerUsername},
        schema::{AliasedAgentConfig, Config, SimplexConfig},
    };

    use super::*;

    fn fixture(address: &str) -> (SimplexChannel, SimplexConfig) {
        let mut config = Config::default();
        config.channels.simplex.insert(
            "personal".into(),
            SimplexConfig {
                enabled: true,
                websocket_url: format!("ws://{address}"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
                bridge_command: Vec::new(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "assistant".into(),
            AliasedAgentConfig {
                channels: vec!["simplex.personal".into()],
                ..Default::default()
            },
        );
        config.peer_groups.insert(
            "owner".into(),
            PeerGroupConfig {
                channel: "simplex.personal".into(),
                external_peers: vec![PeerUsername("17".into())],
                ..Default::default()
            },
        );
        let live = LiveConfig::new(config);
        let settings = live
            .snapshot()
            .channels
            .simplex
            .get("personal")
            .cloned()
            .unwrap();
        (
            SimplexChannel::new("personal".into(), live.handle()),
            settings,
        )
    }

    #[tokio::test]
    async fn reconnect_recovery_settles_only_currently_authorized_live_text() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (channel, settings) = fixture(&address.to_string());
        let now = Utc::now();
        let rendered = "*Bold* _italic_";
        let placeholder = simplex_progress("processing");
        let interrupted = simplex_progress("interrupted");

        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let responses = [
                json!({"type":"activeUser","user":{"userId":1}}),
                json!({"type":"apiChats","chats":[
                    {"chatInfo":{"type":"direct","contact":{"contactId":17}}},
                    {"chatInfo":{"type":"direct","contact":{"contactId":18}}}
                ]}),
                json!({"type":"apiChat","chat":{"chatItems":[
                    {
                        "chatDir":{"type":"directSnd"},
                        "meta":{
                            "itemId":42,
                            "itemLive":true,
                            "createdAt":(now - chrono::Duration::hours(2)).to_rfc3339()
                        },
                        "content":{
                            "type":"sndMsgContent",
                            "msgContent":{"type":"text","text":rendered}
                        }
                    },
                    {
                        "chatDir":{"type":"directSnd"},
                        "meta":{
                            "itemId":43,
                            "itemLive":true,
                            "createdAt":now.to_rfc3339()
                        },
                        "content":{
                            "type":"sndMsgContent",
                            "msgContent":{"type":"text","text":placeholder}
                        }
                    },
                    {
                        "chatDir":{"type":"directRcv"},
                        "meta":{
                            "itemId":44,
                            "itemLive":true,
                            "createdAt":now.to_rfc3339()
                        },
                        "content":{
                            "type":"rcvMsgContent",
                            "msgContent":{"type":"text","text":"received"}
                        }
                    },
                    {
                        "chatDir":{"type":"directSnd"},
                        "meta":{
                            "itemId":42,
                            "itemLive":true,
                            "createdAt":now.to_rfc3339()
                        },
                        "content":{
                            "type":"sndMsgContent",
                            "msgContent":{"type":"text","text":rendered}
                        }
                    }
                ]}}),
                json!({"type":"apiChat","chat":{"chatItems":[{
                    "chatDir":{"type":"directSnd"},
                    "meta":{
                        "itemId":45,
                        "itemLive":true,
                        "createdAt":now.to_rfc3339()
                    },
                    "content":{
                        "type":"sndMsgContent",
                        "msgContent":{"type":"text","text":"not authorized"}
                    }
                }]}}),
                json!({"type":"chatItemUpdated"}),
                json!({"type":"chatItemDeleted"}),
            ];
            let mut commands = Vec::with_capacity(responses.len());
            for response in responses {
                let frame = socket.next().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                commands.push(frame["cmd"].as_str().unwrap().to_owned());
                socket
                    .send(Message::Text(
                        json!({"corrId":frame["corrId"],"resp":response})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            commands
        });

        let mut cli = Cli::connect(&settings, "personal").await.unwrap();
        recover(&channel, &mut cli).await.unwrap();
        let commands = server.await.unwrap();
        assert_eq!(
            commands[..4],
            [
                "/u",
                "/_get chats 1 count=20",
                "/_get chat @17 count=20",
                "/_get chat @18 count=20",
            ]
        );
        assert!(commands[4].starts_with("/_update item @17 42 json "));
        let update: Value =
            serde_json::from_str(commands[4].split_once(" json ").unwrap().1).unwrap();
        assert_eq!(
            update["msgContent"]["text"],
            format!("{rendered}\n\n{interrupted}")
        );
        assert_eq!(commands[5], "/_delete item @17 43 broadcast");
    }
}

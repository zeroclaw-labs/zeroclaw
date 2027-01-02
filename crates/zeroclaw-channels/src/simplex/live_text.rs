use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{SimplexChannel, cli::Cli, format::simplex_text_messages};

pub(super) struct LiveText {
    contact: String,
    items: Vec<Item>,
    text: String,
    last_receipt: Option<String>,
    closed: bool,
    create_unconfirmed: bool,
}

struct Item {
    id: u64,
    text: String,
    live: bool,
}

impl LiveText {
    pub(super) fn new(contact: String) -> Self {
        Self {
            contact,
            items: Vec::new(),
            text: String::new(),
            last_receipt: None,
            closed: false,
            create_unconfirmed: false,
        }
    }

    pub(super) fn owns(&self, contact: &str, id: u64) -> bool {
        self.contact == contact
            && (self.create_unconfirmed || self.items.iter().any(|item| item.id == id))
    }

    pub(super) async fn apply(
        &mut self,
        channel: &SimplexChannel,
        cli: &mut Cli,
        request: &Value,
    ) -> Result<()> {
        ensure!(
            !self.closed && request["contact"].as_str() == Some(&self.contact),
            "simplex_live_scope_mismatch"
        );
        let kind = request["type"]
            .as_str()
            .context("simplex_live_command_missing")?;
        let text = request["text"].as_str().unwrap_or_default();
        let receipt = request["receipt"].as_str();
        // A new model attempt may replace uncommitted text. Other status
        // events still cannot overwrite visible progress.
        let reset = kind == "live_status" && request["reset"] == true;
        if (kind == "live_status" && !self.text.is_empty() && !reset)
            || (kind == "live_flush"
                && receipt.is_some()
                && receipt == self.last_receipt.as_deref())
        {
            return Ok(());
        }
        let cancelling = kind == "live_cancel";
        ensure!(
            cancelling || !self.create_unconfirmed,
            "simplex_live_create_unconfirmed"
        );
        let live = matches!(kind, "live_start" | "live_status" | "live_update");
        let interrupted;
        let text = if cancelling {
            interrupted = if self.text.is_empty() || !channel.allowed(&self.contact, false) {
                String::new()
            } else {
                format!(
                    "{}\n\n{}",
                    self.text,
                    request["interrupted"].as_str().unwrap_or_default()
                )
            };
            interrupted.as_str()
        } else {
            text
        };
        ensure!(text.len() <= 1024 * 1024, "simplex_live_text_limit");
        let messages = simplex_text_messages(text);
        ensure!(messages.len() <= 128, "simplex_live_chunk_limit");
        let mode = if live { " live=on" } else { "" };
        let contact = &self.contact;
        let check = || {
            ensure!(
                cancelling || channel.allowed(contact, false),
                "simplex_contact_not_authorized"
            );
            Ok::<_, anyhow::Error>(())
        };
        let count = messages.len();
        for (i, text) in messages
            .into_iter()
            .take(if cancelling {
                self.items.len()
            } else {
                usize::MAX
            })
            .enumerate()
        {
            if let Some(item) = self.items.get_mut(i) {
                if item.text == text && item.live == live {
                    continue;
                }
                // Unlike deleting an owned item, editing sends text.
                ensure!(
                    channel.allowed(contact, false),
                    "simplex_contact_not_authorized"
                );
                let body = json!({"msgContent":{"type":"text","text":text},"mentions":{}});
                let reply = cli
                    .command(&format!(
                        "/_update item @{contact} {}{mode} json {body}",
                        item.id
                    ))
                    .await?;
                ensure!(
                    matches!(
                        reply["type"].as_str(),
                        Some("chatItemUpdated" | "chatItemNotChanged")
                    ),
                    "simplex_live_update_ack_missing"
                );
                item.text = text;
                item.live = live;
            } else {
                // Cancellation may clean up only IDs previously acknowledged by the CLI.
                ensure!(!cancelling, "simplex_live_cancel_create_refused");
                check()?;
                let body = json!([{"msgContent":{"type":"text","text":text}}]);
                self.create_unconfirmed = true;
                let reply = cli
                    .command(&format!("/_send @{contact}{mode} json {body}"))
                    .await?;
                let id = reply["chatItems"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find_map(|item| {
                        let info = &item["chatInfo"];
                        let message = &item["chatItem"];
                        if info["type"] != "direct"
                            || info["contact"]["contactId"]
                                .as_u64()
                                .map(|id| id.to_string())
                                .as_deref()
                                != Some(contact)
                            || message["chatDir"]["type"] != "directSnd"
                        {
                            return None;
                        }
                        message["meta"]["itemId"].as_u64().filter(|id| *id != 0)
                    })
                    .context("simplex_live_item_ack_missing")?;
                self.items.push(Item { id, text, live });
                self.create_unconfirmed = false;
            }
        }
        while self.items.len() > count {
            check()?;
            let item = self.items.last().context("simplex_live_item_missing")?;
            cli.command(&format!("/_delete item @{contact} {} broadcast", item.id))
                .await?;
            self.items.pop();
        }
        if reset {
            self.text.clear();
        } else if kind == "live_update" {
            self.text = text.to_owned();
        } else if kind == "live_flush" {
            self.items.clear();
            self.text.clear();
            self.last_receipt = receipt.map(str::to_owned);
        } else if matches!(kind, "live_finish" | "live_cancel") {
            self.closed = true;
        }
        Ok(())
    }
}

//! Decode direct incoming text from the SimpleX CLI response stream.
use serde_json::{Value, json};

fn content(value: &Value) -> Option<&str> {
    match value["type"].as_str()? {
        "text" | "link" => value["text"].as_str(),
        _ => None,
    }
}

fn quote(item: &Value, text: &str) -> String {
    if text.trim_start().starts_with('/') {
        return text.to_owned();
    }
    let quoted = &item["quotedItem"];
    let sender = match quoted["chatDir"]["type"].as_str() {
        Some("directRcv") => "user",
        Some("directSnd") => "assistant",
        _ => return text.to_owned(),
    };
    let Some(original) = content(&quoted["content"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return text.to_owned();
    };
    let original = original.replace("\r\n", "\n").replace('\r', "\n");
    let mut chars = original.chars();
    let mut bounded: String = chars.by_ref().take(1000).collect();
    if chars.next().is_some() {
        bounded.pop();
        bounded.push('\u{2026}');
    }
    let mut result = format!("> Quoted {sender} message:\n");
    for line in bounded.split('\n') {
        result.push_str("> ");
        result.push_str(line);
        result.push('\n');
    }
    result.push('\n');
    result.push_str(text);
    result
}

pub(super) fn text_events(response: &Value) -> impl Iterator<Item = Value> {
    response["chatItems"]
        .as_array()
        .filter(|_| response["type"] == "newChatItems")
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let info = &entry["chatInfo"];
            let item = &entry["chatItem"];
            let body = &item["content"];
            if info["type"] != "direct"
                || item["chatDir"]["type"] != "directRcv"
                || body["type"] != "rcvMsgContent"
            {
                return None;
            }
            let contact = info["contact"]["contactId"].as_u64().filter(|id| *id > 0)?;
            let id = item["meta"]["itemId"].as_u64().filter(|id| *id > 0)?;
            let text = content(&body["msgContent"])?;
            Some(json!({
                "type": "message", "contact": contact.to_string(),
                "id": id.to_string(), "text": quote(item, text),
            }))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_private_replies_without_preview_metadata_or_command_rewrites() {
        let mut item = json!({
            "chatInfo":{"type":"direct","contact":{"contactId":17}},
            "chatItem":{
                "chatDir":{"type":"directRcv"}, "meta":{"itemId":42},
                "content":{"type":"rcvMsgContent","msgContent":{"type":"link","text":"Read this","preview":{"title":"ignore"}}},
                "quotedItem":{"chatDir":{"type":"directSnd"},"content":{"type":"text","text":"First\r\n/stop"}}
            }
        });
        let response = |item| json!({"type":"newChatItems","chatItems":[item]});
        assert_eq!(
            text_events(&response(item.clone())).next().unwrap()["text"],
            "> Quoted assistant message:\n> First\n> /stop\n\nRead this"
        );
        item["chatItem"]["content"]["msgContent"]["text"] = json!("/clear");
        assert_eq!(
            text_events(&response(item.clone())).next().unwrap()["text"],
            "/clear"
        );
        item["chatItem"]["chatDir"]["type"] = json!("directSnd");
        assert!(text_events(&response(item)).next().is_none());
    }
}

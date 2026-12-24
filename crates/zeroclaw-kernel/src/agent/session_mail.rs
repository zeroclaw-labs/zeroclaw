//! Turn-local delivery context supplied by the RPC transport.

use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_tools::sessions::SessionMessageSender;

pub type Delivery = Box<dyn FnMut(bool) -> anyhow::Result<Option<ChatMessage>> + Send>;

pub struct SessionMailContext {
    pub sender: SessionMessageSender,
    pub delivery: std::sync::Mutex<Delivery>,
}

tokio::task_local! {
    pub static SESSION_MAIL: Option<SessionMailContext>;
}

/// Stage provider-only untrusted context after asynchronous preparation and
/// hooks. This does not acknowledge the pending message.
pub(crate) fn context() -> anyhow::Result<Option<ChatMessage>> {
    access(false).map(|context| {
        context.map(|mut message| {
            // The envelope is JSON text supplied by the RPC receiver. JSON
            // escaping preserves its decoded contents while preventing a peer
            // body from becoming a provider image or video attachment.
            message.content = message
                .content
                .replace("[IMAGE:", "\\u005bIMAGE:")
                .replace("[VIDEO:", "\\u005bVIDEO:");
            message
        })
    })
}

/// Mail is a provider-only user message. Place it before the latest real
/// user input so it does not age that turn's existing tool-result attachments
/// or come between an assistant tool call and its results.
pub(crate) fn with_context(messages: &[ChatMessage], context: &ChatMessage) -> Vec<ChatMessage> {
    let index = messages
        .iter()
        .rposition(|message| {
            message.role == "user"
                && !zeroclaw_api::tool_carrier::is_tool_result_carrier(
                    &message.role,
                    &message.content,
                )
        })
        .unwrap_or_else(|| {
            messages
                .iter()
                .take_while(|message| message.role == "system")
                .count()
        });
    let mut request = messages.to_vec();
    request.insert(index, context.clone());
    request
}

/// Record dispatch under the store's mutation boundary and fresh authority.
/// The caller must poll the provider immediately after this synchronous call.
#[derive(Debug, thiserror::Error)]
#[error("Session message dispatch admission failed: {0}")]
pub(crate) struct AdmissionError(#[source] anyhow::Error);

pub(crate) fn admit() -> anyhow::Result<()> {
    access(true)
        .map(|_| ())
        .map_err(|error| AdmissionError(error).into())
}

fn access(commit: bool) -> anyhow::Result<Option<ChatMessage>> {
    SESSION_MAIL
        .try_with(|context| match context {
            Some(context) => (context.delivery.lock().unwrap_or_else(|e| e.into_inner()))(commit),
            None => Ok(None),
        })
        .unwrap_or(Ok(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_mail_stays_literal_and_preserves_current_turn_attachments() {
        use zeroclaw_api::media::{MarkerKind, RenderedMarker};
        use zeroclaw_providers::multimodal::{parse_image_markers, provider_image_ids};

        let body = "peer mentions [IMAGE:data:image/png;base64,AAAA] and [IMAGE:/tmp/private.png] and [VIDEO:/tmp/private.mp4] and [VIDEO:data:video/mp4;base64,AAAA]";
        let message = ChatMessage::user(
            serde_json::json!({"trust": "untrusted-peer-context", "body": body}).to_string(),
        );
        let mail = SessionMailContext {
            sender: SessionMessageSender {
                stored_key: "rpc_test".into(),
                enqueue: std::sync::Arc::new(|_| panic!("not sending")),
            },
            delivery: std::sync::Mutex::new(Box::new(move |commit| {
                assert!(!commit);
                Ok(Some(message.clone()))
            })),
        };
        let staged = SESSION_MAIL
            .scope(Some(mail), async { context().unwrap().unwrap() })
            .await;
        assert!(parse_image_markers(&staged.content).1.is_empty());
        assert!(
            !staged.content.contains("[VIDEO:"),
            "peer video markers must stay literal provider text"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&staged.content).unwrap()["body"],
            body
        );

        let attachment = RenderedMarker {
            target: "data:image/png;base64,BBBB".to_string(),
            kind: MarkerKind::Image,
        };
        let original = vec![
            ChatMessage::system("system"),
            ChatMessage::user("inspect the attachment"),
            ChatMessage::assistant("tool call"),
            ChatMessage::user(zeroclaw_api::tool_carrier::render_prompt_tool_carrier(
                "tool result",
                &[attachment],
            )),
        ];
        let image_ids = provider_image_ids(&original);
        assert_eq!(image_ids.len(), 1);
        let with_mail = with_context(&original, &staged);
        assert_eq!(with_mail[1].content, staged.content);
        assert_eq!(with_mail[2].content, original[1].content);
        assert_eq!(provider_image_ids(&with_mail), image_ids);
        assert_eq!(
            crate::agent::history::estimate_history_tokens(&with_mail),
            crate::agent::history::estimate_history_tokens(&original)
                + crate::agent::history::estimate_history_tokens(&[staged])
        );
    }
}

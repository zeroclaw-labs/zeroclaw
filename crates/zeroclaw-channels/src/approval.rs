//! Pending channel approvals and transport-independent reply capture.

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-matrix",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
use std::sync::Arc;

/// A reply carries transport evidence. Current authorization remains a live
/// operation supplied by the receiving adapter, rather than stored policy.
#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    test,
    feature = "channel-matrix",
    feature = "channel-lark",
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) struct PendingApprovalReply<'a> {
    pub(crate) token: &'a str,
    pub(crate) response: zeroclaw_api::channel::ChannelApprovalResponse,
    pub(crate) actor: zeroclaw_api::session_events::EventActor,
    pub(crate) destination: &'a str,
}

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    test,
    feature = "channel-matrix",
    feature = "channel-lark",
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
impl PendingApprovalReply<'_> {
    pub(crate) fn rejection_evidence(&self) -> serde_json::Value {
        serde_json::json!({
            "request_id": self.token, "destination": self.destination,
            "actor": self.actor, "response": self.response,
        })
    }
}

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    test,
    feature = "channel-lark",
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) fn reply_actor(
    channel: &impl zeroclaw_api::attribution::Attributable,
    responder_id: &str,
) -> zeroclaw_api::session_events::EventActor {
    use zeroclaw_api::session_events::EventActor;
    if responder_id.trim().is_empty() || channel.alias().trim().is_empty() {
        EventActor::System {
            component: "approval_identity_unavailable".into(),
        }
    } else {
        EventActor::ChannelResponder {
            channel: format!(
                "{}.{}",
                channel.role().composite_type().unwrap_or("channel"),
                channel.alias()
            ),
            responder_id: responder_id.into(),
        }
    }
}

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    test,
    feature = "channel-matrix",
    feature = "channel-lark",
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) struct ApprovalReplySink {
    pub(crate) audit: Option<Arc<dyn zeroclaw_api::session_events::capture::PreparedToolPort>>,
    pub(crate) sender: tokio::sync::oneshot::Sender<zeroclaw_api::channel::ApprovalReplyResult>,
}

/// Deliver through the original reply sink only after persistence and current
/// authorization. Each adapter retains ownership of its registry and UI state.
#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    test,
    feature = "channel-matrix",
    feature = "channel-lark",
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) async fn deliver_approval_reply(
    entry: ApprovalReplySink,
    reply: PendingApprovalReply<'_>,
    authorize: impl Fn() -> bool + Send,
) -> anyhow::Result<crate::util::PendingApprovalResolution> {
    if entry.sender.is_closed() {
        if let Some(audit) = entry.audit {
            audit
                .record_approval_reply_rejected(
                    "receiver_closed".into(),
                    reply.rejection_evidence(),
                )
                .await
                .map_err(zeroclaw_api::session_events::capture::capture_stopped)?;
        }
        return Ok(crate::util::PendingApprovalResolution::ReceiverClosed);
    }
    let reply_event_id = if let Some(audit) = &entry.audit {
        match audit
            .record_approval_reply(
                reply.actor.clone(),
                reply.response.clone(),
                serde_json::json!({
                    "request_id":reply.token, "destination":reply.destination,
                }),
            )
            .await
        {
            Ok(event) => Some(event),
            Err(error) => {
                let (handler_error, waiter_error) =
                    zeroclaw_api::session_events::capture::share_capture_failure(error);
                let _ = entry.sender.send(Err(waiter_error));
                return Err(handler_error);
            }
        }
    } else {
        None
    };
    if !authorize() {
        if let Some(audit) = &entry.audit
            && let Err(error) = audit
                .record_approval_reply_rejected(
                    "unauthorized_responder".into(),
                    reply.rejection_evidence(),
                )
                .await
        {
            let (handler_error, waiter_error) =
                zeroclaw_api::session_events::capture::share_capture_failure(error);
            let _ = entry.sender.send(Err(waiter_error));
            return Err(handler_error);
        }
        return Ok(crate::util::PendingApprovalResolution::Rejected);
    }
    if entry
        .sender
        .send(Ok(
            zeroclaw_api::channel::AttributedApprovalResponse::operator(reply.response.clone())
                .with_reply_event_id(reply_event_id),
        ))
        .is_ok()
    {
        Ok(crate::util::PendingApprovalResolution::Resolved)
    } else {
        if let Some(audit) = entry.audit {
            audit
                .record_approval_reply_rejected(
                    "receiver_closed".into(),
                    reply.rejection_evidence(),
                )
                .await
                .map_err(zeroclaw_api::session_events::capture::capture_stopped)?;
        }
        Ok(crate::util::PendingApprovalResolution::ReceiverClosed)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    pub(crate) struct Audit {
        pub(crate) arrived: tokio::sync::Notify,
        pub(crate) release: tokio::sync::Notify,
        pub(crate) fail_reply: bool,
        pub(crate) fail_rejection: bool,
        pub(crate) replies: parking_lot::Mutex<
            Vec<(
                zeroclaw_api::session_events::EventActor,
                zeroclaw_api::channel::ChannelApprovalResponse,
            )>,
        >,
        pub(crate) rejections: parking_lot::Mutex<Vec<(String, serde_json::Value)>>,
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::session_events::capture::PreparedToolPort for Audit {
        async fn verify_action(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn request_approval(
            &self,
            _: zeroclaw_api::session_events::capture::ApprovalRequestIntent,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn resolve_approval(
            &self,
            _: zeroclaw_api::channel::ChannelApprovalResponse,
            _: &str,
            _: Option<zeroclaw_api::session_events::EventId>,
            _: serde_json::Value,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn invalidate(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn start(
            &self,
        ) -> anyhow::Result<Arc<dyn zeroclaw_api::session_events::capture::ToolObservationPort>>
        {
            unreachable!()
        }
        async fn record_approval_reply(
            &self,
            actor: zeroclaw_api::session_events::EventActor,
            response: zeroclaw_api::channel::ChannelApprovalResponse,
            _: serde_json::Value,
        ) -> anyhow::Result<zeroclaw_api::session_events::EventId> {
            self.arrived.notify_one();
            self.release.notified().await;
            if self.fail_reply {
                return Err(std::io::Error::other("reply_observation_failed").into());
            }
            self.replies.lock().push((actor, response));
            Ok(zeroclaw_api::session_events::EventId::parse(
                "fixture-recorded-reply",
            )?)
        }
        async fn record_approval_reply_rejected(
            &self,
            classification: String,
            evidence: serde_json::Value,
        ) -> anyhow::Result<()> {
            if self.fail_rejection {
                return Err(std::io::Error::other("rejection_observation_failed").into());
            }
            self.rejections.lock().push((classification, evidence));
            Ok(())
        }
    }
}

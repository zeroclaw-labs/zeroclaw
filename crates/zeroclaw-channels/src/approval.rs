//! Pending channel approvals and transport-independent reply capture.

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
use std::collections::HashMap;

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

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) trait ApprovalRegistration {
    fn registration_id(&self) -> uuid::Uuid;
}

#[cfg(test)]
impl ApprovalRegistration for uuid::Uuid {
    fn registration_id(&self) -> uuid::Uuid {
        *self
    }
}

/// Removes a pending approval if its requesting future is cancelled.
///
/// The guard is armed immediately after registration. Normal cleanup removes
/// the entry before disarming so cancellation while waiting for the map lock
/// cannot leave a stale token behind.
#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) struct PendingApprovalGuard<V: ApprovalRegistration + Send + 'static> {
    pending: Arc<tokio::sync::Mutex<HashMap<String, V>>>,
    token: Option<String>,
    registration_id: uuid::Uuid,
}

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
impl<V: ApprovalRegistration + Send + 'static> PendingApprovalGuard<V> {
    pub(crate) async fn register(
        pending: Arc<tokio::sync::Mutex<HashMap<String, V>>>,
        token: String,
        value: V,
    ) -> anyhow::Result<Self> {
        let registration_id = value.registration_id();
        let mut entries = pending.lock().await;
        let std::collections::hash_map::Entry::Vacant(entry) = entries.entry(token.clone()) else {
            anyhow::bail!("approval_token_already_registered");
        };
        entry.insert(value);
        drop(entries);
        // Insertion and arming the owner have no suspension between them.
        Ok(Self {
            pending,
            token: Some(token),
            registration_id,
        })
    }

    /// The inbound handler removed the entry, or cleanup removed it normally.
    pub(crate) fn disarm(&mut self) {
        self.token = None;
    }

    #[cfg(any(
        feature = "channel-lark",
        feature = "channel-slack",
        feature = "channel-discord"
    ))]
    pub(crate) fn registration_id(&self) -> uuid::Uuid {
        self.registration_id
    }

    /// Remove the pending entry before disarming the cancellation guard.
    pub(crate) async fn remove(&mut self) {
        let Some(token) = self.token.as_deref() else {
            return;
        };
        let mut pending = self.pending.lock().await;
        if pending
            .get(token)
            .is_some_and(|entry| entry.registration_id() == self.registration_id)
        {
            pending.remove(token);
        }
        self.token = None;
    }
}

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
impl<V: ApprovalRegistration + Send + 'static> Drop for PendingApprovalGuard<V> {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        let pending = Arc::clone(&self.pending);
        let registration_id = self.registration_id;
        let removed = if let Ok(mut entries) = pending.try_lock() {
            if entries
                .get(&token)
                .is_some_and(|entry| entry.registration_id() == registration_id)
            {
                entries.remove(&token);
            }
            true
        } else {
            false
        };
        if removed {
            return;
        }
        zeroclaw_spawn::spawn!(async move {
            let mut entries = pending.lock().await;
            if entries
                .get(&token)
                .is_some_and(|entry| entry.registration_id() == registration_id)
            {
                entries.remove(&token);
            }
        });
    }
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
pub(crate) struct PendingApproval {
    pub(crate) registration_id: uuid::Uuid,
    pub(crate) audit: Option<Arc<dyn zeroclaw_api::session_events::capture::PreparedToolPort>>,
    pub(crate) sender: tokio::sync::oneshot::Sender<zeroclaw_api::channel::ApprovalReplyResult>,
    pub(crate) destination: String,
    pub(crate) tool_name: String,
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
impl ApprovalRegistration for PendingApproval {
    fn registration_id(&self) -> uuid::Uuid {
        self.registration_id
    }
}

#[cfg(any(
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-mattermost",
    feature = "channel-discord",
    feature = "channel-matrix",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PendingApprovalResolution {
    #[cfg(any(
        test,
        feature = "whatsapp-web",
        feature = "channel-mattermost",
        feature = "channel-discord",
        feature = "channel-matrix",
        feature = "channel-lark",
        feature = "channel-signal",
        feature = "channel-slack",
        feature = "channel-telegram"
    ))]
    NotFound,
    Rejected,
    Resolved,
    ReceiverClosed,
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-matrix",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
impl PendingApprovalResolution {
    #[cfg(any(feature = "channel-matrix", feature = "channel-slack", test))]
    pub(crate) fn suppresses_message(self) -> bool {
        !matches!(self, Self::NotFound)
    }
}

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
    pub(crate) registration_id: Option<uuid::Uuid>,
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
    test,
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
async fn record_rejection(
    pending: &tokio::sync::Mutex<HashMap<String, PendingApproval>>,
    reply: &PendingApprovalReply<'_>,
    registration_id: uuid::Uuid,
    audit: Option<Arc<dyn zeroclaw_api::session_events::capture::PreparedToolPort>>,
    classification: &str,
) -> anyhow::Result<()> {
    let Some(audit) = audit else { return Ok(()) };
    let result = audit
        .record_approval_reply_rejected(classification.into(), reply.rejection_evidence())
        .await;
    if let Err(error) = result {
        let (handler_error, waiter_error) =
            zeroclaw_api::session_events::capture::share_capture_failure(error);
        let entry = {
            let mut pending = pending.lock().await;
            if pending
                .get(reply.token)
                .is_some_and(|entry| entry.registration_id == registration_id)
            {
                pending.remove(reply.token)
            } else {
                None
            }
        };
        if let Some(entry) = entry {
            let _ = entry.sender.send(Err(waiter_error));
        }
        return Err(handler_error);
    }
    Ok(())
}

#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) async fn resolve_pending_approval(
    pending: &tokio::sync::Mutex<HashMap<String, PendingApproval>>,
    reply: PendingApprovalReply<'_>,
    authorize: impl Fn() -> bool + Send,
) -> anyhow::Result<(PendingApprovalResolution, Option<String>)> {
    let allowed = authorize();
    let mut entries = pending.lock().await;
    let Some(entry) = entries.get(reply.token) else {
        return Ok((PendingApprovalResolution::NotFound, None));
    };
    if reply
        .registration_id
        .is_some_and(|expected| expected != entry.registration_id)
    {
        return Ok((PendingApprovalResolution::NotFound, None));
    }
    if !allowed || reply.destination.is_empty() || reply.destination != entry.destination {
        let registration_id = entry.registration_id;
        let audit = entry.audit.clone();
        drop(entries);
        record_rejection(
            pending,
            &reply,
            registration_id,
            audit,
            if !allowed {
                "unauthorized_responder"
            } else {
                "wrong_destination"
            },
        )
        .await?;
        return Ok((PendingApprovalResolution::Rejected, None));
    }
    let Some(entry) = entries.remove(reply.token) else {
        return Ok((PendingApprovalResolution::NotFound, None));
    };
    drop(entries);
    let tool_name = entry.tool_name;
    let resolution = deliver_approval_reply(
        ApprovalReplySink {
            audit: entry.audit,
            sender: entry.sender,
        },
        reply,
        authorize,
    )
    .await?;
    Ok((
        resolution,
        (resolution == PendingApprovalResolution::Resolved).then_some(tool_name),
    ))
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
) -> anyhow::Result<PendingApprovalResolution> {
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
        return Ok(PendingApprovalResolution::ReceiverClosed);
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
        return Ok(PendingApprovalResolution::Rejected);
    }
    if entry
        .sender
        .send(Ok(
            zeroclaw_api::channel::AttributedApprovalResponse::operator(reply.response.clone())
                .with_reply_event_id(reply_event_id),
        ))
        .is_ok()
    {
        Ok(PendingApprovalResolution::Resolved)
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
        Ok(PendingApprovalResolution::ReceiverClosed)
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

#[cfg(test)]
mod tests {
    use super::test_support::Audit;
    use super::*;

    #[tokio::test]
    async fn shared_reply_capture_precedes_delivery_and_rechecks_live_authority() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use zeroclaw_api::channel::ChannelApprovalResponse;
        use zeroclaw_api::session_events::EventActor;
        for case in [
            "delivered",
            "capture_failed",
            "revoked",
            "replacement",
            "receiver_closed",
        ] {
            let audit = Arc::new(Audit {
                arrived: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                fail_reply: case == "capture_failed",
                fail_rejection: false,
                replies: parking_lot::Mutex::new(Vec::new()),
                rejections: parking_lot::Mutex::new(Vec::new()),
            });
            let pending = tokio::sync::Mutex::new(HashMap::new());
            let registration_id = uuid::Uuid::new_v4();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut rx = Some(rx);
            pending.lock().await.insert(
                "token".into(),
                PendingApproval {
                    registration_id,
                    audit: Some(audit.clone()),
                    sender: tx,
                    destination: "room".into(),
                    tool_name: "tool".into(),
                },
            );
            let permitted = AtomicBool::new(true);
            let actor = EventActor::ChannelResponder {
                channel: "slack.fixture".into(),
                responder_id: "fixture-operator".into(),
            };
            let resolving = resolve_pending_approval(
                &pending,
                PendingApprovalReply {
                    token: "token",
                    registration_id: Some(registration_id),
                    response: ChannelApprovalResponse::AlwaysApprove,
                    actor: actor.clone(),
                    destination: "room",
                },
                || permitted.load(Ordering::SeqCst),
            );
            tokio::pin!(resolving);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::select! {
                    biased;
                    result = &mut resolving => panic!("reply completed before append: {result:?}"),
                    _ = audit.arrived.notified() => {}
                }
            })
            .await
            .expect("append reached");
            assert!(matches!(
                rx.as_mut().unwrap().try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            assert!(
                pending.lock().await.is_empty(),
                "callback claims the original registration"
            );
            let mut successor = None;
            if case == "replacement" {
                let (tx, replacement_rx) = tokio::sync::oneshot::channel();
                pending.lock().await.insert(
                    "token".into(),
                    PendingApproval {
                        registration_id: uuid::Uuid::new_v4(),
                        audit: None,
                        sender: tx,
                        destination: "room".into(),
                        tool_name: "successor".into(),
                    },
                );
                successor = Some(replacement_rx);
            }
            if case == "receiver_closed" {
                drop(rx.take());
            }
            if case == "revoked" {
                permitted.store(false, Ordering::SeqCst);
            }
            audit.release.notify_one();
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), resolving)
                .await
                .expect("append completed");
            if case == "capture_failed" {
                let handler_error = result.unwrap_err();
                let waiter_error = rx.take().unwrap().await.unwrap().unwrap_err();
                for error in [&handler_error, &waiter_error] {
                    assert!(zeroclaw_api::session_events::capture::is_capture_stopped(
                        error
                    ));
                    assert!(error.chain().any(|source| source.is::<std::io::Error>()));
                }
                assert!(audit.replies.lock().is_empty());
            } else {
                let resolution = result.unwrap().0;
                if case == "revoked" {
                    assert_eq!(resolution, PendingApprovalResolution::Rejected);
                    assert!(rx.take().unwrap().await.is_err());
                    assert_eq!(audit.rejections.lock()[0].0, "unauthorized_responder");
                } else if case == "receiver_closed" {
                    assert_eq!(resolution, PendingApprovalResolution::ReceiverClosed);
                    assert_eq!(audit.rejections.lock()[0].0, "receiver_closed");
                } else {
                    assert_eq!(resolution, PendingApprovalResolution::Resolved);
                    let reply = rx.take().unwrap().await.unwrap().unwrap();
                    assert_eq!(reply.response, ChannelApprovalResponse::AlwaysApprove);
                    assert_eq!(
                        reply.reply_event_id.as_ref().map(|id| id.as_str()),
                        Some("fixture-recorded-reply")
                    );
                }
                assert_eq!(
                    *audit.replies.lock(),
                    vec![(actor, ChannelApprovalResponse::AlwaysApprove)]
                );
            }
            if let Some(mut successor) = successor {
                assert!(matches!(
                    successor.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert_eq!(pending.lock().await["token"].tool_name, "successor");
            }
        }
    }

    #[tokio::test]
    async fn rejection_capture_failure_reaches_both_callback_and_waiter() {
        let audit = Arc::new(Audit {
            arrived: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            fail_reply: false,
            fail_rejection: true,
            replies: parking_lot::Mutex::new(Vec::new()),
            rejections: parking_lot::Mutex::new(Vec::new()),
        });
        let pending = tokio::sync::Mutex::new(HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "token".into(),
            PendingApproval {
                registration_id: uuid::Uuid::new_v4(),
                audit: Some(audit),
                sender: tx,
                destination: "room".into(),
                tool_name: "tool".into(),
            },
        );
        let error = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "token",
                registration_id: None,
                response: zeroclaw_api::channel::ChannelApprovalResponse::Approve,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture".into(),
                },
                destination: "wrong-room",
            },
            || true,
        )
        .await
        .unwrap_err();
        let waiter_error = rx.await.unwrap().unwrap_err();
        for error in [error, waiter_error] {
            assert!(zeroclaw_api::session_events::capture::is_capture_stopped(
                &error
            ));
            assert!(error.chain().any(|source| source.is::<std::io::Error>()));
        }
        assert!(pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn rejected_reply_retains_the_original_actor_and_decision() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        use zeroclaw_api::session_events::EventActor;
        for closed in [false, true] {
            let audit = Arc::new(Audit {
                arrived: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                fail_reply: false,
                fail_rejection: false,
                replies: parking_lot::Mutex::new(Vec::new()),
                rejections: parking_lot::Mutex::new(Vec::new()),
            });
            let pending = tokio::sync::Mutex::new(HashMap::new());
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut rx = Some(rx);
            if closed {
                drop(rx.take());
            }
            pending.lock().await.insert(
                "token".into(),
                PendingApproval {
                    registration_id: uuid::Uuid::new_v4(),
                    audit: Some(audit.clone()),
                    sender: tx,
                    destination: "room".into(),
                    tool_name: "tool".into(),
                },
            );
            let actor = EventActor::ChannelResponder {
                channel: "slack.fixture".into(),
                responder_id: "fixture-operator".into(),
            };
            let resolution = resolve_pending_approval(
                &pending,
                PendingApprovalReply {
                    token: "token",
                    registration_id: None,
                    response: ChannelApprovalResponse::AlwaysApprove,
                    actor: actor.clone(),
                    destination: "room",
                },
                || closed,
            )
            .await
            .unwrap()
            .0;
            assert_eq!(
                resolution,
                if closed {
                    PendingApprovalResolution::ReceiverClosed
                } else {
                    PendingApprovalResolution::Rejected
                }
            );
            let records = audit.rejections.lock();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].1["actor"], serde_json::to_value(actor).unwrap());
            assert_eq!(
                records[0].1["response"],
                serde_json::to_value(ChannelApprovalResponse::AlwaysApprove).unwrap()
            );
            assert!(audit.replies.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn stale_button_registration_cannot_answer_a_reused_token() {
        let pending = tokio::sync::Mutex::new(HashMap::new());
        let registration_id = uuid::Uuid::new_v4();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "token".into(),
            PendingApproval {
                registration_id,
                audit: None,
                sender: tx,
                destination: "room".into(),
                tool_name: "successor".into(),
            },
        );
        let result = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "token",
                registration_id: Some(uuid::Uuid::new_v4()),
                response: zeroclaw_api::channel::ChannelApprovalResponse::Approve,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture".into(),
                },
                destination: "room",
            },
            || true,
        )
        .await
        .unwrap();
        assert_eq!(result.0, PendingApprovalResolution::NotFound);
        assert_eq!(
            pending.lock().await["token"].registration_id,
            registration_id
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn approval_actor_uses_transport_identity_or_an_honest_system_fallback() {
        use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
        struct Surface(&'static str);
        impl Attributable for Surface {
            fn role(&self) -> Role {
                Role::Channel(ChannelKind::Slack)
            }
            fn alias(&self) -> &str {
                self.0
            }
        }
        assert_eq!(
            reply_actor(&Surface("fixture"), "operator"),
            zeroclaw_api::session_events::EventActor::ChannelResponder {
                channel: "slack.fixture".into(),
                responder_id: "operator".into(),
            }
        );
        assert!(matches!(
            reply_actor(&Surface(""), "operator"),
            zeroclaw_api::session_events::EventActor::System { .. }
        ));
        assert!(matches!(
            reply_actor(&Surface("fixture"), ""),
            zeroclaw_api::session_events::EventActor::System { .. }
        ));
    }

    #[tokio::test]
    async fn pending_approval_guard_removes_entry_after_cancellation() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let (armed_tx, armed_rx) = tokio::sync::oneshot::channel();
        let task_pending = Arc::clone(&pending);
        let task = zeroclaw_spawn::spawn!(async move {
            let _guard = PendingApprovalGuard::register(
                task_pending,
                "cancelled".into(),
                uuid::Uuid::new_v4(),
            )
            .await
            .expect("register");
            let _ = armed_tx.send(());
            std::future::pending::<()>().await;
        });
        armed_rx.await.unwrap();
        task.abort();
        let _ = task.await;
        assert!(!pending.lock().await.contains_key("cancelled"));
    }

    #[tokio::test]
    async fn pending_approval_guard_remove_takes_entry_and_disarms_drop() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let mut guard = PendingApprovalGuard::register(
            Arc::clone(&pending),
            "removed".into(),
            uuid::Uuid::new_v4(),
        )
        .await
        .expect("register");
        guard.remove().await;
        assert!(!pending.lock().await.contains_key("removed"));
        let replacement = uuid::Uuid::new_v4();
        pending.lock().await.insert("removed".into(), replacement);
        drop(guard);
        assert_eq!(pending.lock().await.get("removed"), Some(&replacement));
    }

    #[tokio::test]
    async fn pending_approval_guard_disarm_leaves_entry_on_drop() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let registration = uuid::Uuid::new_v4();
        let mut guard =
            PendingApprovalGuard::register(Arc::clone(&pending), "claimed".into(), registration)
                .await
                .expect("register");
        guard.disarm();
        drop(guard);
        assert_eq!(pending.lock().await.get("claimed"), Some(&registration));
    }

    #[tokio::test]
    async fn duplicate_approval_registration_preserves_the_original_waiter() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let original = uuid::Uuid::new_v4();
        let _guard =
            PendingApprovalGuard::register(Arc::clone(&pending), "same-token".into(), original)
                .await
                .expect("register");
        assert!(
            PendingApprovalGuard::register(
                Arc::clone(&pending),
                "same-token".into(),
                uuid::Uuid::new_v4(),
            )
            .await
            .is_err()
        );
        assert_eq!(pending.lock().await.get("same-token"), Some(&original));
    }

    #[tokio::test]
    async fn stale_approval_cleanup_preserves_reused_tokens() {
        for cleanup in ["remove", "drop", "contended_drop"] {
            let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
            let mut old = PendingApprovalGuard::register(
                Arc::clone(&pending),
                "reused".into(),
                uuid::Uuid::new_v4(),
            )
            .await
            .expect("register original");
            // An inbound callback takes the original entry before doing I/O.
            pending.lock().await.remove("reused");
            let replacement = uuid::Uuid::new_v4();
            let _new =
                PendingApprovalGuard::register(Arc::clone(&pending), "reused".into(), replacement)
                    .await
                    .expect("register successor");
            match cleanup {
                "remove" => {
                    old.remove().await;
                    drop(old);
                }
                "drop" => drop(old),
                "contended_drop" => {
                    let entries = pending.lock().await;
                    drop(old);
                    drop(entries);
                    // The pending map and successor guard own two references.
                    // Wait until the scheduled cleanup releases its own one.
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while Arc::strong_count(&pending) > 2 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("cleanup finished");
                }
                _ => unreachable!(),
            }
            assert_eq!(pending.lock().await.get("reused"), Some(&replacement));
        }
    }

    #[tokio::test]
    async fn approval_resolution_requires_authorized_responder_and_destination() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "approval-id".to_string(),
            PendingApproval {
                registration_id: uuid::Uuid::new_v4(),
                audit: zeroclaw_api::session_events::capture::current_tool_preparation(),
                sender: tx,
                destination: "room-a".to_string(),
                tool_name: "tool".to_string(),
            },
        );

        let rejected_responder = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "approval-id",
                registration_id: None,
                response: ChannelApprovalResponse::Approve,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture_approval".into(),
                },
                destination: "room-a",
            },
            || false,
        )
        .await
        .expect("resolve")
        .0;
        assert_eq!(rejected_responder, PendingApprovalResolution::Rejected);
        assert!(
            rejected_responder.suppresses_message(),
            "a rejected reply for a known approval must not reach normal dispatch"
        );
        assert!(pending.lock().await.contains_key("approval-id"));

        let rejected_destination = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "approval-id",
                registration_id: None,
                response: ChannelApprovalResponse::Deny,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture_approval".into(),
                },
                destination: "room-b",
            },
            || true,
        )
        .await
        .expect("resolve")
        .0;
        assert_eq!(rejected_destination, PendingApprovalResolution::Rejected);
        assert!(
            rejected_destination.suppresses_message(),
            "a cross-destination reply for a known approval must not reach normal dispatch"
        );
        assert!(pending.lock().await.contains_key("approval-id"));

        let resolved = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "approval-id",
                registration_id: None,
                response: ChannelApprovalResponse::AlwaysApprove,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture_approval".into(),
                },
                destination: "room-a",
            },
            || true,
        )
        .await
        .expect("resolve")
        .0;
        assert_eq!(resolved, PendingApprovalResolution::Resolved);
        assert!(resolved.suppresses_message());
        assert_eq!(
            rx.await.unwrap().unwrap().response,
            ChannelApprovalResponse::AlwaysApprove
        );
        assert!(pending.lock().await.is_empty());

        let not_found = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "missing-approval-id",
                registration_id: None,
                response: ChannelApprovalResponse::Approve,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture_approval".into(),
                },
                destination: "room-a",
            },
            || true,
        )
        .await
        .expect("resolve")
        .0;
        assert_eq!(not_found, PendingApprovalResolution::NotFound);
        assert!(
            !not_found.suppresses_message(),
            "ordinary text must continue when no pending approval owns its token"
        );
    }

    #[tokio::test]
    async fn approval_resolution_reports_closed_receiver_as_failure() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        pending.lock().await.insert(
            "approval-id".to_string(),
            PendingApproval {
                registration_id: uuid::Uuid::new_v4(),
                audit: zeroclaw_api::session_events::capture::current_tool_preparation(),
                sender: tx,
                destination: "room-a".to_string(),
                tool_name: "tool".to_string(),
            },
        );

        let resolution = resolve_pending_approval(
            &pending,
            PendingApprovalReply {
                token: "approval-id",
                registration_id: None,
                response: ChannelApprovalResponse::Approve,
                actor: zeroclaw_api::session_events::EventActor::System {
                    component: "fixture_approval".into(),
                },
                destination: "room-a",
            },
            || true,
        )
        .await
        .expect("resolve")
        .0;
        assert_eq!(resolution, PendingApprovalResolution::ReceiverClosed);
        assert!(
            resolution.suppresses_message(),
            "a consumed approval must not fall through after its receiver closes"
        );
        assert!(pending.lock().await.is_empty());
    }
}

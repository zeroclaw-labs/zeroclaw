//! The agent's approval bridge: a synthetic [`Channel`] that fans a single
//! tool-approval request out to every registered `ask_user` back-channel (ACP
//! editor, WebSocket dashboard, …) and returns the first decisive answer.

use std::sync::Arc;

use crate::agent::agent::{RoutedApproval, resolve_routed_approval};
use crate::tools::PerToolChannelHandle;
use zeroclaw_api::channel::{
    AttributedApprovalResponse, Channel, ChannelApprovalRequest, ChannelMessage, SendMessage,
};

pub(crate) struct AskUserApprovalBridge {
    handles: PerToolChannelHandle,
    route: Option<zeroclaw_config::autonomy::ApprovalRoute>,
}

impl AskUserApprovalBridge {
    pub(crate) fn new(
        handles: PerToolChannelHandle,
        route: Option<zeroclaw_config::autonomy::ApprovalRoute>,
    ) -> Self {
        Self { handles, route }
    }
}

impl ::zeroclaw_api::attribution::Attributable for AskUserApprovalBridge {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::Cli)
    }
    fn alias(&self) -> &str {
        "agent-approval-bridge"
    }
}

#[async_trait::async_trait]
impl Channel for AskUserApprovalBridge {
    fn name(&self) -> &str {
        "agent-approval-bridge"
    }

    async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
        Ok(())
    }

    async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        Ok(())
    }

    /// Non-attributed entry point, kept for trait completeness: delegates to
    /// [`Self::request_approval_attributed`] and drops the attribution so the
    /// fan-out logic lives in exactly one place.
    async fn request_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::ChannelApprovalResponse>> {
        Ok(self
            .request_approval_attributed(recipient, request)
            .await?
            .map(|attributed| attributed.response))
    }

    async fn request_approval_attributed(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> anyhow::Result<Option<AttributedApprovalResponse>> {
        self.fan_out(recipient, request, None).await
    }

    /// Fan out with the caller's response budget, handed to each
    /// back-channel's own `request_approval_attributed_with_timeout`, so a
    /// back-channel with a shorter built-in deadline does not cut a longer
    /// budget short. A configured approval route keeps its own timeout.
    async fn request_approval_attributed_with_timeout(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
        timeout: std::time::Duration,
    ) -> anyhow::Result<Option<AttributedApprovalResponse>> {
        self.fan_out(recipient, request, Some(timeout)).await
    }
}

impl AskUserApprovalBridge {
    async fn fan_out(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
        timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<Option<AttributedApprovalResponse>> {
        let inherited_route = if let Some(route) = &self.route {
            match resolve_routed_approval(&self.handles, route, recipient, request).await {
                // Cross-crate construction: `AttributedApprovalResponse` is
                // `#[non_exhaustive]`, so struct-literal syntax is forbidden
                // from here. Build via the dedicated constructors.
                RoutedApproval::Decided {
                    response,
                    decider,
                    source,
                    decided_by_user,
                } => {
                    return Ok(Some(
                        AttributedApprovalResponse::from_runtime(response, source)
                            .with_decider_opt(decider)
                            .with_user(decided_by_user),
                    ));
                }
                RoutedApproval::Fallthrough => {
                    // explicit InheritOriginator → originating fan-out below
                    true
                }
            }
        } else {
            false
        };

        let channels: Vec<(String, Arc<dyn Channel>)> = self
            .handles
            .read()
            .iter()
            .map(|(name, channel)| (name.clone(), Arc::clone(channel)))
            .collect();
        if channels.is_empty() {
            return Ok(Some(AttributedApprovalResponse::from_runtime(
                zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                zeroclaw_api::channel::ApprovalSource::Unavailable,
            )));
        }
        let mut saw_error = false;
        for (channel_name, channel) in &channels {
            // Ask for the ATTRIBUTED response, not the legacy one: a back-channel
            // that synthesizes `Some(Deny)` on timeout reports that provenance
            // here, and calling `request_approval` would discard it and relabel
            // the runtime's deny as the operator's.
            let answer = match timeout {
                Some(timeout) => {
                    channel
                        .request_approval_attributed_with_timeout(recipient, request, timeout)
                        .await
                }
                None => {
                    channel
                        .request_approval_attributed(recipient, request)
                        .await
                }
            };
            match answer {
                // The deciding back-channel's name travels back on the response
                // itself, so a concurrent fan-out on the same bridge instance
                // cannot overwrite this call's attribution.
                Ok(Some(attributed)) => {
                    return Ok(Some(attributed.with_decider(channel_name.clone())));
                }
                Ok(None) => continue,
                Err(e) => {
                    saw_error = true;
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "tool": request.tool_name,
                                "channel": channel_name,
                                "error": format!("{}", e),
                            })),
                        "channel approval request failed"
                    );
                }
            }
        }
        if inherited_route || saw_error {
            return Ok(Some(AttributedApprovalResponse::from_runtime(
                zeroclaw_api::channel::ChannelApprovalResponse::Deny,
                if saw_error {
                    zeroclaw_api::channel::ApprovalSource::Unreachable
                } else {
                    zeroclaw_api::channel::ApprovalSource::Unavailable
                },
            )));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::RwLock;
    use std::collections::HashMap;
    use zeroclaw_api::channel::ChannelApprovalResponse;

    /// A back-channel that approves only when the recipient matches its
    /// configured target, abstaining (`Ok(None)`) for anything else. Lets a
    /// test make a specific back-channel "win" a fan-out deterministically.
    struct RecipientScopedApprover {
        name: String,
        approves_recipient: String,
    }

    impl ::zeroclaw_api::attribution::Attributable for RecipientScopedApprover {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Cli,
            )
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl Channel for RecipientScopedApprover {
        fn name(&self) -> &str {
            &self.name
        }
        async fn send(&self, _m: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn request_approval(
            &self,
            recipient: &str,
            _r: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
            if recipient == self.approves_recipient {
                Ok(Some(ChannelApprovalResponse::Approve))
            } else {
                Ok(None)
            }
        }
    }

    fn approver(name: &str, approves_recipient: &str) -> Arc<dyn Channel> {
        Arc::new(RecipientScopedApprover {
            name: name.to_string(),
            approves_recipient: approves_recipient.to_string(),
        })
    }

    /// A back-channel whose prompt timed out, so it synthesizes `Some(Deny)`
    /// the way Discord / Matrix / Telegram / Slack / the gateway WS all do.
    struct TimedOutApprover {
        name: String,
    }

    impl ::zeroclaw_api::attribution::Attributable for TimedOutApprover {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Cli,
            )
        }
        fn alias(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl Channel for TimedOutApprover {
        fn name(&self) -> &str {
            &self.name
        }
        async fn send(&self, _m: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn request_approval_attributed(
            &self,
            _recipient: &str,
            _r: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            Ok(Some(
                zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    zeroclaw_api::channel::ApprovalSource::TimedOut,
                ),
            ))
        }
    }

    /// The fan-out must not launder a back-channel's synthesized timeout into an
    /// operator decision.
    ///
    /// This is the regression: the bridge used to call the legacy
    /// `request_approval`, which returns a bare `Some(Deny)` that is
    /// indistinguishable from a real "no", and then stamped `Operator` on it.
    /// The gate then told the model "Denied by user." for a prompt no human
    /// ever saw. The bridge now asks for the attributed response and forwards
    /// the provenance untouched, adding only the deciding channel's name.
    #[tokio::test]
    async fn fanout_preserves_a_backchannel_synthesized_timeout() {
        let bridge = AskUserApprovalBridge::new(
            handles_with(vec![Arc::new(TimedOutApprover {
                name: "discord".to_string(),
            })]),
            None,
        );

        let decided = bridge
            .request_approval_attributed("user-A", &req())
            .await
            .unwrap()
            .expect("a synthesized deny is still a response");

        assert_eq!(decided.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            decided.source,
            zeroclaw_api::channel::ApprovalSource::TimedOut,
            "the back-channel's runtime provenance must survive the fan-out"
        );
        assert!(decided.source.is_runtime_fail_closed());
        assert_eq!(
            decided.decided_by.as_deref(),
            Some("discord"),
            "the fan-out still names which surface produced the outcome"
        );
    }

    /// The complement: a back-channel that a person actually answered still
    /// reports `Operator`, so the fix does not simply blanket-neutralize every
    /// denial.
    #[tokio::test]
    async fn fanout_keeps_operator_provenance_for_a_real_answer() {
        let bridge =
            AskUserApprovalBridge::new(handles_with(vec![approver("acp", "user-A")]), None);

        let decided = bridge
            .request_approval_attributed("user-A", &req())
            .await
            .unwrap()
            .expect("a back-channel approved");

        assert_eq!(
            decided.source,
            zeroclaw_api::channel::ApprovalSource::Operator
        );
        assert!(!decided.source.is_runtime_fail_closed());
    }

    fn handles_with(channels: Vec<Arc<dyn Channel>>) -> PerToolChannelHandle {
        let map: HashMap<String, Arc<dyn Channel>> = channels
            .into_iter()
            .map(|c| (c.name().to_string(), c))
            .collect();
        Arc::new(RwLock::new(map))
    }

    fn req() -> ChannelApprovalRequest {
        ChannelApprovalRequest {
            tool_name: "shell".to_string(),
            arguments_summary: "ls".to_string(),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        }
    }

    #[tokio::test]
    async fn attributes_decision_to_the_backchannel_that_answered() {
        // "ws" abstains for this recipient and "acp" approves it, so the
        // attribution must name "acp" — proving the deciding surface travels
        // with the response rather than defaulting to the bridge's own name.
        let bridge = AskUserApprovalBridge::new(
            handles_with(vec![approver("ws", "nobody"), approver("acp", "user-A")]),
            None,
        );

        let decided = bridge
            .request_approval_attributed("user-A", &req())
            .await
            .unwrap()
            .expect("a back-channel approved");

        assert_eq!(decided.response, ChannelApprovalResponse::Approve);
        assert_eq!(decided.decided_by.as_deref(), Some("acp"));
    }

    #[tokio::test]
    async fn concurrent_fanouts_keep_their_own_attribution() {
        let bridge = Arc::new(AskUserApprovalBridge::new(
            handles_with(vec![
                approver("chan-A", "user-A"),
                approver("chan-B", "user-B"),
            ]),
            None,
        ));

        let bridge_a = Arc::clone(&bridge);
        let bridge_b = Arc::clone(&bridge);
        let (ra, rb) = tokio::join!(
            zeroclaw_spawn::spawn!(async move {
                bridge_a
                    .request_approval_attributed("user-A", &req())
                    .await
                    .unwrap()
            }),
            zeroclaw_spawn::spawn!(async move {
                bridge_b
                    .request_approval_attributed("user-B", &req())
                    .await
                    .unwrap()
            }),
        );

        let ra = ra.unwrap().expect("chan-A approved user-A");
        let rb = rb.unwrap().expect("chan-B approved user-B");
        assert_eq!(ra.decided_by.as_deref(), Some("chan-A"));
        assert_eq!(rb.decided_by.as_deref(), Some("chan-B"));
    }

    #[tokio::test]
    async fn all_backchannels_abstain_yields_no_decision() {
        let bridge = AskUserApprovalBridge::new(handles_with(vec![approver("ws", "nobody")]), None);
        assert!(
            bridge
                .request_approval_attributed("user-A", &req())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn empty_backchannel_registry_fails_closed() {
        let bridge = AskUserApprovalBridge::new(handles_with(vec![]), None);
        let decided = bridge
            .request_approval_attributed("user-A", &req())
            .await
            .unwrap()
            .expect("an empty registry must become a runtime denial");

        assert_eq!(decided.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            decided.source,
            zeroclaw_api::channel::ApprovalSource::Unavailable
        );
    }

    #[tokio::test]
    async fn inherited_route_fails_closed_when_all_originators_abstain() {
        let bridge = AskUserApprovalBridge::new(
            handles_with(vec![approver("ws", "nobody")]),
            Some(zeroclaw_config::autonomy::ApprovalRoute {
                approver_channel: "ops".into(),
                approver_recipient: Some("operator".into()),
                on_no_approver: zeroclaw_config::autonomy::OnNoApprover::InheritOriginator,
                timeout_secs: 1,
            }),
        );
        let decided = bridge
            .request_approval_attributed("user-A", &req())
            .await
            .unwrap()
            .expect("an exhausted inherited route must become a runtime denial");

        assert_eq!(decided.response, ChannelApprovalResponse::Deny);
        assert_eq!(
            decided.source,
            zeroclaw_api::channel::ApprovalSource::Unavailable
        );
        assert!(decided.decided_by.is_none());
    }
}

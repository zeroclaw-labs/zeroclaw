//! Send-only channel maps must not retain an unstarted XMPP connection.
//! The listener's registry is the authority for the authenticated account.

use super::{CRON_CHANNEL_REGISTRY, ConfiguredChannel, composite_channel_key};
use std::{collections::HashMap, sync::Arc};
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

pub(super) fn bind_live_senders(
    mut map: HashMap<String, Arc<dyn Channel>>,
    configured: &[ConfiguredChannel],
) -> HashMap<String, Arc<dyn Channel>> {
    for account in configured.iter().filter(|c| c.channel.name() == "xmpp") {
        let sender: Arc<dyn Channel> = Arc::new(LiveXmppSender {
            key: composite_channel_key("xmpp", account.alias.as_deref()),
            alias: account.alias.clone().unwrap_or_default(),
        });
        // Preserve both the exact account key and any unambiguous singleton key.
        for channel in map.values_mut() {
            if Arc::ptr_eq(channel, &account.channel) {
                *channel = Arc::clone(&sender);
            }
        }
    }
    map
}

struct LiveXmppSender {
    key: String,
    alias: String,
}

impl zeroclaw_api::attribution::Attributable for LiveXmppSender {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Channel(zeroclaw_api::attribution::ChannelKind::Xmpp)
    }

    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait::async_trait]
impl Channel for LiveXmppSender {
    fn name(&self) -> &str {
        "xmpp"
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        use zeroclaw_log::Instrument;
        let span = zeroclaw_log::attribution_span!(self);
        async {
            // Clone only the current handle, releasing the registry lock before I/O.
            // Never fall back to a different account or a new, unstarted client.
            let channel = CRON_CHANNEL_REGISTRY
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .and_then(|channels| channels.get(&self.key).cloned());
            let channel = channel.ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(serde_json::json!({
                            "reason": "xmpp_account_not_active",
                        })),
                    "XMPP account is not active in the daemon"
                );
                anyhow::Error::msg(super::channel_runtime_cli_string_with_args(
                    "cli-channels-xmpp-account-live-required",
                    &[("account", self.key.as_str())],
                ))
            })?;
            channel.send(message).await
        }
        .instrument(span)
        .await
    }

    async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        anyhow::bail!("XMPP send-only handle cannot start a listener")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::{
        build_channel_map, prepare_live_channel_registry, publish_cron_channel_registry,
        tests::{CronChannelRegistryRestore, STARTUP_REGISTRY_TEST_LOCK},
    };
    use zeroclaw_config::schema::{Config, XmppConfig};
    use zeroclaw_runtime::sop::approval::{
        ApprovalNoticeKind, ApprovalRouteAdapter, ChannelRouteAdapter, GateNotice,
    };

    struct RecordingXmpp(tokio::sync::mpsc::UnboundedSender<SendMessage>);

    impl zeroclaw_api::attribution::Attributable for RecordingXmpp {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Channel(zeroclaw_api::attribution::ChannelKind::Xmpp)
        }
        fn alias(&self) -> &str {
            "private"
        }
    }

    #[async_trait::async_trait]
    impl Channel for RecordingXmpp {
        fn name(&self) -> &str {
            "xmpp"
        }
        async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
            self.0.send(message.clone())?;
            Ok(())
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn config(aliases: &[&str], root: &std::path::Path) -> Config {
        let mut config = Config {
            config_path: root.join("config.toml"),
            data_dir: root.join("data"),
            ..Config::default()
        };
        for alias in aliases {
            config.channels.xmpp.insert(
                (*alias).into(),
                XmppConfig {
                    enabled: true,
                    username: format!("{alias}@example.test"),
                    ..Default::default()
                },
            );
        }
        config
    }

    fn recording_account(
        alias: &str,
    ) -> (
        ConfiguredChannel,
        tokio::sync::mpsc::UnboundedReceiver<SendMessage>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            ConfiguredChannel {
                display_name: "XMPP",
                alias: Some(alias.into()),
                channel: Arc::new(RecordingXmpp(tx)),
            },
            rx,
        )
    }

    #[tokio::test]
    async fn xmpp_offline_notice_is_account_attributed_in_captured_logs() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut logs = zeroclaw_log::subscribe_or_install();
        let sender = LiveXmppSender {
            key: "xmpp.attribution_probe".into(),
            alias: "attribution_probe".into(),
        };
        let error = sender
            .send(&SendMessage::new("notice", "alice@example.test"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("xmpp.attribution_probe"));
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let event = logs.recv().await.unwrap();
                if event["zeroclaw"]["channel"] == "xmpp.attribution_probe"
                    && event["attributes"]["reason"] == "xmpp_account_not_active"
                {
                    break event;
                }
            }
        })
        .await
        .expect("offline warning must reach account-filtered log consumers");
        assert_eq!(event["zeroclaw"]["channel_type"], "xmpp");
        assert_eq!(event["zeroclaw"]["channel_alias"], "attribution_probe");
        assert!(event["attributes"].get("channel").is_none());
    }

    #[tokio::test]
    async fn xmpp_approval_routes_follow_daemon_start_reload_and_shutdown() {
        let _serial = STARTUP_REGISTRY_TEST_LOCK.lock().await;
        let previous = CRON_CHANNEL_REGISTRY.read().unwrap().clone();
        let _restore = CronChannelRegistryRestore(previous);
        prepare_live_channel_registry(true);
        // SOP adapters are built before channel listeners publish their handles.
        let tmp = tempfile::tempdir().unwrap();
        let map = build_channel_map(&config(&["private"], tmp.path()));
        let message = SendMessage::new("offline", "alice@example.test");
        let error = map["xmpp.private"].send(&message).await.unwrap_err();
        assert!(error.to_string().contains("xmpp.private"));
        let adapter = ChannelRouteAdapter::new(map.clone(), tokio::runtime::Handle::current());
        let context = serde_json::json!({});
        let notice = GateNotice {
            run_id: "run-test",
            sop_name: "triage",
            step: 1,
            context: &context,
            gate_prompt: None,
            revision: 0,
            edit_field: None,
            can_revise: false,
        };
        let (first, mut first_rx) = recording_account("private");
        let (_first_registry, first_lease) = publish_cron_channel_registry(&[first]);
        adapter
            .deliver(
                ApprovalNoticeKind::Request,
                "xmpp.private:alice@example.test",
                &notice,
            )
            .unwrap();
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), first_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.recipient, "alice@example.test");
        assert!(delivered.content.contains("approve run-test"));
        assert!(delivered.suppress_voice);

        let (replacement, mut replacement_rx) = recording_account("private");
        let (_replacement_registry, replacement_lease) =
            publish_cron_channel_registry(&[replacement]);
        drop(first_lease);
        adapter
            .deliver(
                ApprovalNoticeKind::Escalation,
                "xmpp.private:alice@example.test",
                &notice,
            )
            .unwrap();
        let delivered =
            tokio::time::timeout(std::time::Duration::from_secs(2), replacement_rx.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(delivered.recipient, "alice@example.test");
        assert!(
            first_rx.try_recv().is_err(),
            "retired handle must not receive the escalation"
        );
        drop(replacement_lease);
        assert!(map["xmpp.private"].send(&message).await.is_err());
        assert!(map["xmpp"].send(&message).await.is_err());
    }

    #[tokio::test]
    async fn xmpp_approval_routes_never_substitute_another_account() {
        let _serial = STARTUP_REGISTRY_TEST_LOCK.lock().await;
        let previous = CRON_CHANNEL_REGISTRY.read().unwrap().clone();
        let _restore = CronChannelRegistryRestore(previous);
        let tmp = tempfile::tempdir().unwrap();
        let map = build_channel_map(&config(&["private", "other"], tmp.path()));
        assert!(
            !map.contains_key("xmpp"),
            "multiple accounts have no bare shortcut"
        );
        let (other, mut other_rx) = recording_account("other");
        let (_registry, _lease) = publish_cron_channel_registry(&[other]);
        let message = SendMessage::new("notice", "alice@example.test");
        assert!(map["xmpp.private"].send(&message).await.is_err());
        assert!(other_rx.try_recv().is_err());
        map["xmpp.other"].send(&message).await.unwrap();
        assert_eq!(other_rx.recv().await.unwrap().content, "notice");
    }
}

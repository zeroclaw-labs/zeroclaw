//! One supervised listener owns one task and cancellation lifetime.
//! The parent is still the only owner of whole-generation shutdown.
#[cfg(any(test, feature = "channel-telegram", feature = "channel-slack"))]
use super::Channel;
use super::{ConfiguredChannel, prepare_supervised_channel, spawn_supervised_listener};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::channel::ChannelMessage;

pub(super) struct ListenerTasks {
    root: CancellationToken,
    // Adapters with retained outbound handles must receive the very same
    // lifetime at construction, before those handles enter any registry.
    prepared: std::collections::HashMap<String, CancellationToken>,
    running: Vec<Listener>,
}

struct Listener {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl ListenerTasks {
    pub(super) fn new(root: CancellationToken) -> Self {
        Self {
            root,
            prepared: Default::default(),
            running: Vec::new(),
        }
    }

    #[cfg(any(feature = "channel-telegram", feature = "channel-slack"))]
    pub(super) fn wrap(
        this: &mut Option<&mut Self>,
        channel: Arc<dyn Channel>,
        alias: &str,
        cfg: &dyn zeroclaw_config::schema::HasReplyPacing,
    ) -> Arc<dyn Channel> {
        use crate::paced_channel::PacedChannel;
        let Some(this) = this.as_deref_mut() else {
            return PacedChannel::wrap(channel, cfg);
        };
        let cancel = this.root.child_token();
        let key = super::composite_channel_key(channel.name(), Some(alias));
        this.prepared.insert(key, cancel.clone());
        PacedChannel::wrap_supervised(channel, cfg, cancel)
    }

    pub(super) fn start(
        &mut self,
        channel: &ConfiguredChannel,
        tx: mpsc::Sender<ChannelMessage>,
        initial_backoff: u64,
        max_backoff: u64,
    ) {
        let key = super::composite_channel_key(channel.channel.name(), channel.alias.as_deref());
        let cancel = self
            .prepared
            .remove(&key)
            .unwrap_or_else(|| self.root.child_token());
        prepare_supervised_channel(&channel.channel, &cancel);
        let task = spawn_supervised_listener(
            Arc::clone(&channel.channel),
            channel.alias.clone(),
            tx,
            initial_backoff,
            max_backoff,
            cancel.clone(),
        );
        self.running.push(Listener { cancel, task });
    }

    pub(super) async fn shutdown(mut self) {
        for listener in &self.running {
            listener.cancel.cancel();
        }
        for listener in &mut self.running {
            let _ = (&mut listener.task).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;
    use zeroclaw_api::attribution::{Attributable, Role};

    struct Probe(&'static str, Arc<Notify>);

    impl Attributable for Probe {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Telegram)
        }
        fn alias(&self) -> &str {
            self.0
        }
    }

    #[async_trait::async_trait]
    impl Channel for Probe {
        fn name(&self) -> &str {
            "probe"
        }
        async fn send(&self, _: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn listen(&self, _tx: mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
            self.1.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn retiring_one_listener_leaves_its_sibling_and_parent_running() {
        let root = CancellationToken::new();
        let mut listeners = ListenerTasks::new(root.clone());
        let (tx, mut rx) = mpsc::channel(2);
        for alias in ["one", "two"] {
            let ready = Arc::new(Notify::new());
            let channel = ConfiguredChannel {
                display_name: "Probe",
                alias: Some(alias.into()),
                channel: Arc::new(Probe(alias, ready.clone())),
            };
            listeners.start(&channel, tx.clone(), 1, 2);
            tokio::time::timeout(Duration::from_secs(3), ready.notified())
                .await
                .unwrap();
        }
        drop(tx);
        let mut first = listeners.running.remove(0);
        first.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(3), &mut first.task)
            .await
            .unwrap()
            .unwrap();
        assert!(!root.is_cancelled());
        assert!(!listeners.running[0].cancel.is_cancelled());
        assert!(!listeners.running[0].task.is_finished());
        assert!(!rx.is_closed());
        root.cancel();
        tokio::time::timeout(Duration::from_secs(3), listeners.shutdown())
            .await
            .unwrap();
        assert!(rx.recv().await.is_none());
    }
}

//! One supervised listener owns one task and cancellation lifetime.
//! The parent is still the only owner of whole-generation shutdown.
#[cfg(any(feature = "channel-telegram", feature = "channel-slack"))]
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

pub(super) struct Envelope {
    pub(super) message: ChannelMessage,
    pub(super) life: CancellationToken,
}

struct Listener {
    key: String,
    forwarder: tokio::task::JoinHandle<()>,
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
        tx: mpsc::Sender<Envelope>,
        initial_backoff: u64,
        max_backoff: u64,
    ) -> tokio::sync::oneshot::Sender<()> {
        let key = super::composite_channel_key(channel.channel.name(), channel.alias.as_deref());
        let cancel = self
            .prepared
            .remove(&key)
            .unwrap_or_else(|| self.root.child_token());
        prepare_supervised_channel(&channel.channel, &cancel);
        // Give the unchanged adapter API a bounded ingress. Attach the
        // lifetime before messages from different listeners share a queue.
        let (input, mut incoming) = mpsc::channel(100);
        let (admit, ready) = tokio::sync::oneshot::channel();
        let life = cancel.clone();
        let forwarder = zeroclaw_spawn::spawn!(async move {
            let admitted = tokio::select! {
                biased;
                _=life.cancelled()=>false,
                ok=ready=>ok.is_ok(),
            };
            if admitted {
                loop {
                    let message: ChannelMessage = tokio::select! {
                        biased;
                        _=life.cancelled()=>break,
                        item=incoming.recv()=>match item {Some(msg)=>msg,None=>return},
                    };
                    let capacity = tokio::select! {
                        biased;
                        _=life.cancelled()=>None,
                        permit=tx.reserve()=>permit.ok(),
                    };
                    if let Some(permit) = capacity {
                        permit.send(Envelope {
                            message,
                            life: life.clone(),
                        });
                    } else {
                        super::ModelPickerDispatchOwnership::hold(&message.id).release();
                        break;
                    }
                }
            }
            // A dropped private queue has no dispatcher to settle these
            // deliveries. Only settle this lifetime's messages.
            incoming.close();
            while let Some(message) = incoming.recv().await {
                super::ModelPickerDispatchOwnership::hold(&message.id).release();
            }
        });
        let task = spawn_supervised_listener(
            Arc::clone(&channel.channel),
            channel.alias.clone(),
            input,
            initial_backoff,
            max_backoff,
            cancel.clone(),
        );
        self.running.push(Listener {
            key,
            cancel,
            task,
            forwarder,
        });
        admit
    }

    pub(super) fn lifetimes(&self) -> std::collections::HashMap<String, CancellationToken> {
        self.running
            .iter()
            .map(|listener| (listener.key.clone(), listener.cancel.clone()))
            .collect()
    }

    pub(super) async fn retire(&mut self, key: &str) -> bool {
        let Some(index) = self.running.iter().position(|l| l.key == key) else {
            return false;
        };
        let mut listener = self.running.swap_remove(index);
        listener.cancel.cancel();
        let stopped = (&mut listener.task).await.is_ok();
        let drained = (&mut listener.forwarder).await.is_ok();
        zeroclaw_runtime::health::forget_stopped_listener(key);
        drained && stopped
    }

    pub(super) async fn shutdown(mut self) {
        for listener in &self.running {
            listener.cancel.cancel();
        }
        for listener in &mut self.running {
            let _ = (&mut listener.task).await;
            let _ = (&mut listener.forwarder).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Channel;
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
            listeners
                .start(&channel, tx.clone(), 1, 2)
                .send(())
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), ready.notified())
                .await
                .unwrap();
        }
        drop(tx);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), listeners.retire("probe.one"))
                .await
                .unwrap()
        );
        let health = zeroclaw_runtime::health::snapshot();
        assert!(!health.components.contains_key("channel:probe.one"));
        assert!(health.components.contains_key("channel:probe.two"));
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

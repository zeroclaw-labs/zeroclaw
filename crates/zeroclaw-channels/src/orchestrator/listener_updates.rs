//! One control queue per installed channel supervisor. Only a single
//! verified alias transition can own the queue until it is acknowledged.
use super::{
    ActiveChannelAliases, Config, ConfiguredChannel, ListenerTasks, composite_channel_key,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::channel::ListenerHealth;
use zeroclaw_runtime::live_config_authority::{ListenerOwner, ListenerReceipt, PreparedListener};

pub(super) struct Command {
    pub(super) family: String,
    pub(super) alias: String,
    pub(super) enable: bool,
    pub(super) receipt: ListenerReceipt,
    _permit: OwnedSemaphorePermit,
}

pub(super) struct Owner {
    root: CancellationToken,
    tx: mpsc::Sender<Command>,
    // Witnesses for the actual running listeners. Never infer lifetime
    // from the desired config: a disabled alias may be enabled again.
    installed: parking_lot::Mutex<HashMap<String, CancellationToken>>,
    transition: Arc<Semaphore>,
}

impl Owner {
    pub(super) fn new(root: CancellationToken) -> (Arc<Self>, mpsc::Receiver<Command>) {
        let (tx, rx) = mpsc::channel(1);
        let owner = Arc::new(Self {
            root,
            tx,
            installed: Default::default(),
            transition: Arc::new(Semaphore::new(1)),
        });
        (owner, rx)
    }

    pub(super) fn bind(&self, listeners: &ListenerTasks) {
        *self.installed.lock() = listeners.lifetimes();
    }
}

fn enabled(config: &Config, family: &str, alias: &str) -> Option<bool> {
    match family {
        "telegram" => config
            .channels
            .telegram
            .get(alias)
            .map(|entry| entry.enabled),
        "slack" => config.channels.slack.get(alias).map(|entry| entry.enabled),
        _ => None,
    }
}

fn eligible(current: &Config, next: &Config, family: &str, alias: &str) -> bool {
    if alias.is_empty() || alias.contains('.') || !matches!(family, "telegram" | "slack") {
        return false;
    }
    if family == "telegram" && !cfg!(feature = "channel-telegram")
        || family == "slack" && !cfg!(feature = "channel-slack")
    {
        return false;
    }
    let key = composite_channel_key(family, Some(alias));
    let active = ActiveChannelAliases::compute(next);
    let old = ActiveChannelAliases::compute(current);
    if !active.contains(&key)
        || active.approval_route_bindings.contains(&key)
        || old.approval_route_bindings.contains(&key)
        || active.approval_route_bindings != old.approval_route_bindings
    {
        return false;
    }
    let owners = next
        .agents
        .values()
        .filter(|agent| {
            agent.enabled && agent.channels.iter().any(|binding| binding.as_str() == key)
        })
        .count();
    let Some(turn_on) = enabled(next, family, alias) else {
        return false;
    };
    let before = enabled(current, family, alias).unwrap_or(false);
    before != turn_on
        && (active.all_known_bindings.is_empty() || owners == 1)
        && !next.prop_is_env_overridden(&format!("channels.{key}.enabled"))
}

async fn verify(config: &Config, family: &str, alias: &str) -> bool {
    let _ = (config, alias);
    match family {
        #[cfg(feature = "channel-telegram")]
        "telegram" => {
            let Some(entry) = config.channels.telegram.get(alias) else {
                return false;
            };
            // Telegram permits one poller per bot even through different aliases.
            let Some((id, _)) = entry.bot_token.split_once(':') else {
                return false;
            };
            if config.channels.telegram.iter().any(|(other, ch)| {
                other != alias
                    && ch.enabled
                    && ch.bot_token.split_once(':').is_some_and(|(other_id, _)| {
                        id.parse::<u64>().ok() == other_id.parse::<u64>().ok()
                    })
            }) {
                return false;
            }
            crate::telegram::TelegramChannel::verify_listener_start(entry).await
        }
        #[cfg(feature = "channel-slack")]
        "slack" => {
            let Some(entry) = config.channels.slack.get(alias) else {
                return false;
            };
            if config.channels.slack.iter().any(|(other, ch)| {
                other != alias
                    && ch.enabled
                    && (ch.resolved_bot_token() == entry.resolved_bot_token()
                        || (ch.resolved_app_token().is_some()
                            && ch.resolved_app_token() == entry.resolved_app_token()))
            }) {
                return false;
            }
            crate::slack::SlackChannel::verify_listener_start(entry).await
        }
        _ => false,
    }
}

#[async_trait::async_trait]
impl ListenerOwner for Owner {
    async fn prepare(
        &self,
        current: &Config,
        next: &Config,
        path: &[String],
    ) -> Result<Option<PreparedListener>, &'static str> {
        let [root, family, alias, field] = path else {
            return Ok(None);
        };
        if root != "channels" || field != "enabled" || !eligible(current, next, family, alias) {
            return Ok(None);
        }
        if self.root.is_cancelled() || self.tx.is_closed() {
            return Err("Channel supervisor retired");
        }
        let permit = self
            .transition
            .clone()
            .try_acquire_owned()
            .map_err(|_| "A listener transition is still pending")?;
        let reserve = self
            .tx
            .clone()
            .try_reserve_owned()
            .map_err(|_| "Channel supervisor is unavailable")?;
        let key = composite_channel_key(family, Some(alias));
        let retired = self.installed.lock().get(&key).cloned();
        let enable = enabled(next, family, alias) == Some(true);
        if (enable && retired.is_some())
            || retired
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            return Err("Listener state changed, retry after the supervisor settles");
        }
        if enable && !current.channels.has_any_enabled() {
            let mut agents = next
                .agents
                .values()
                .filter(|agent| agent.enabled)
                .peekable();
            if agents.peek().is_none()
                || agents.any(|agent| {
                    super::runtime_defaults_from_config(next, agent.model_provider.as_str())
                        .is_err()
                })
            {
                return Err(
                    "First listener requires configured model providers for enabled agents",
                );
            }
        }
        if enable && !verify(next, family, alias).await {
            return Err("Listener identity could not be verified");
        }
        let family = family.clone();
        let alias = alias.clone();
        Ok(Some(Box::new(move |receipt| {
            if let Some(cancel) = retired {
                cancel.cancel();
            }
            reserve.send(Command {
                family,
                alias,
                enable,
                receipt,
                _permit: permit,
            });
        })))
    }
}

impl Command {
    pub(super) fn key(&self) -> String {
        composite_channel_key(&self.family, Some(&self.alias))
    }
}
pub(super) async fn ready(channel: &dyn super::Channel, root: &CancellationToken) -> bool {
    let observed = async {
        loop {
            match channel.listener_health() {
                Some(ListenerHealth::Healthy) => return true,
                None => return false,
                Some(ListenerHealth::Pending | ListenerHealth::Unhealthy) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _=root.cancelled()=>false,
        done=tokio::time::timeout(std::time::Duration::from_secs(30),observed)=>done.unwrap_or(false),
    }
}

use super::{
    AgentRouter, ChannelConversationOwner, CronChannelRegistryLease,
    DEFAULT_CHANNEL_INITIAL_BACKOFF_SECS, DEFAULT_CHANNEL_MAX_BACKOFF_SECS,
    build_owner_by_channel_key, channel_map_for_agent, configured_channel_map,
    enabled_agent_aliases, listener_tasks::Envelope, publish_cron_channel_registry,
};
use tokio::sync::watch;
use zeroclaw_api::channel::ChannelMessage;
use zeroclaw_runtime::{LiveConfigAuthority, tools::PerToolChannelHandle};

pub(super) enum Input {
    Supervised(mpsc::Receiver<Envelope>, watch::Receiver<AgentRouter>),
    #[cfg(test)]
    Fixture(mpsc::Receiver<ChannelMessage>),
}

impl Input {
    pub(super) async fn recv(
        &mut self,
        router: &mut AgentRouter,
        _root: &CancellationToken,
    ) -> Option<(ChannelMessage, CancellationToken)> {
        match self {
            Self::Supervised(rx, updates) => loop {
                tokio::select! {
                    biased;
                    change=updates.changed()=>{
                        if change.is_err(){return None;}
                        *router=updates.borrow_and_update().clone();
                    }
                    item=rx.recv()=>{
                        let item=item?;
                        // A producer can publish between the select's first
                        // poll and queue delivery. Refresh before admission.
                        if updates.has_changed().unwrap_or(false) {
                            *router=updates.borrow_and_update().clone();
                        }
                        return Some((item.message,item.life));
                    }
                }
            },
            #[cfg(test)]
            Self::Fixture(rx) => rx.recv().await.map(|m| (m, _root.clone())),
        }
    }
    pub(super) fn close(&mut self) {
        match self {
            Self::Supervised(rx, _) => rx.close(),
            #[cfg(test)]
            Self::Fixture(rx) => rx.close(),
        }
    }
}

pub(super) struct Installation {
    authority: LiveConfigAuthority,
    listeners: ListenerTasks,
    channels: Vec<ConfiguredChannel>,
    router: AgentRouter,
    handles: Vec<PerToolChannelHandle>,
    #[cfg(feature = "channel-telegram")]
    tools: Vec<(String, String)>,
    registry: Option<CronChannelRegistryLease>,
    bindings: Vec<zeroclaw_infra::conversation_owners::ConversationOwnerLease>,
}

// This producer is held by the supervisor, including when the last channel
// stops. End of a particular listener must never end the dispatch loop.
pub(super) struct Starting {
    tx: mpsc::Sender<Envelope>,
    rx: mpsc::Receiver<Envelope>,
    admit: tokio::sync::oneshot::Sender<()>,
}

pub(super) struct Routes {
    ingress: mpsc::Sender<Envelope>,
    routes: watch::Sender<AgentRouter>,
}

impl Routes {
    pub(super) fn initial_router(&self) -> AgentRouter {
        self.routes.borrow().clone()
    }
}

impl Installation {
    pub(super) fn new(
        authority: LiveConfigAuthority,
        listeners: ListenerTasks,
        channels: Vec<ConfiguredChannel>,
        router: AgentRouter,
        handles: Vec<PerToolChannelHandle>,
        tools: Vec<(String, String)>,
    ) -> Self {
        #[cfg(not(feature = "channel-telegram"))]
        let _ = tools;
        Self {
            authority,
            listeners,
            channels,
            router,
            handles,
            #[cfg(feature = "channel-telegram")]
            tools,
            registry: None,
            bindings: Vec::new(),
        }
    }

    fn publish_bindings(&mut self) {
        self.bindings = self
            .router
            .by_agent
            .iter()
            .map(|(alias, ctx)| {
                let binding = Arc::new(ChannelConversationOwner {
                    ctx: ctx.clone(),
                    owner_by_channel_key: self.router.owner_by_channel_key.clone(),
                });
                zeroclaw_infra::conversation_owners::publish_conversation_owner(
                    zeroclaw_api::conversation_binding::ConversationSurface::Channel,
                    alias,
                    binding,
                )
            })
            .collect();
    }

    pub(super) async fn prepare_first(
        &mut self,
        config: &Config,
        command: Option<&Command>,
        cancel: &CancellationToken,
    ) -> Option<Starting> {
        let command = command?;
        let [entry] = self.channels.as_slice() else {
            return None;
        };
        if composite_channel_key(entry.channel.name(), entry.alias.as_deref()) != command.key() {
            return None;
        }
        let (tx, rx) = mpsc::channel(100);
        let admit = Self::start(&mut self.listeners, entry, &tx, config);
        ready(entry.channel.as_ref(), cancel)
            .await
            .then_some(Starting { tx, rx, admit })
    }

    /// The first credential can pass identity verification and still fail
    /// to receive. Leave the supervisor accepting a corrective disable and
    /// later retry without publishing any provisional sender.
    pub(super) async fn discard_first(&mut self, command: Command) {
        let previous = configured_channel_map(&self.channels);
        self.listeners.retire(&command.key()).await;
        for handle in &self.handles {
            handle
                .write()
                .retain(|key, ch| !previous.get(key).is_some_and(|old| Arc::ptr_eq(old, ch)));
        }
        self.channels.clear();
        let empty = Arc::new(HashMap::new());
        for ctx in Arc::make_mut(&mut self.router.by_agent).values_mut() {
            Arc::make_mut(ctx).channels_by_name = empty.clone();
        }
        command.receipt.complete(false);
    }

    pub(super) fn launch(
        &mut self,
        owner: &Owner,
        config: &Config,
        first: Option<Starting>,
    ) -> (Input, Routes) {
        let (registry, lease) = publish_cron_channel_registry(&self.channels);
        self.registry = Some(lease);
        // A local RPC session may already exist when the first listener starts.
        self.authority.refresh_local_listener_handles(|alias| {
            (
                HashMap::new(),
                channel_map_for_agent(config, alias, &registry),
            )
        });
        self.publish_bindings();
        let (ingress, rx) = match first {
            Some(Starting { tx, rx, admit }) => {
                let _ = admit.send(());
                (tx, rx)
            }
            None => {
                let (ingress, rx) = mpsc::channel(100);
                for entry in &self.channels {
                    let _ = Self::start(&mut self.listeners, entry, &ingress, config).send(());
                }
                (ingress, rx)
            }
        };
        owner.bind(&self.listeners);
        let (routes, observer) = watch::channel(self.router.clone());
        (Input::Supervised(rx, observer), Routes { ingress, routes })
    }

    fn start(
        listeners: &mut ListenerTasks,
        entry: &ConfiguredChannel,
        tx: &mpsc::Sender<Envelope>,
        cfg: &Config,
    ) -> tokio::sync::oneshot::Sender<()> {
        listeners.start(
            entry,
            tx.clone(),
            cfg.reliability
                .channel_initial_backoff_secs
                .max(DEFAULT_CHANNEL_INITIAL_BACKOFF_SECS),
            cfg.reliability
                .channel_max_backoff_secs
                .max(DEFAULT_CHANNEL_MAX_BACKOFF_SECS),
        )
    }

    fn construct(
        &mut self,
        config: &Config,
        family: &str,
        alias: &str,
    ) -> Option<ConfiguredChannel> {
        let _ = (config, alias);
        match family {
            #[cfg(feature = "channel-telegram")]
            "telegram" => super::configured_telegram(
                &self.authority.live_handle(),
                config,
                &self.authority,
                &self.tools,
                alias,
                &mut Some(&mut self.listeners),
            ),
            #[cfg(feature = "channel-slack")]
            "slack" => super::configured_slack(
                &self.authority.live_handle(),
                config,
                alias,
                &mut Some(&mut self.listeners),
            ),
            _ => None,
        }
    }

    pub(super) async fn apply(
        &mut self,
        command: Command,
        owner: &Owner,
        routes: &mut Routes,
        cancel: &CancellationToken,
    ) {
        let key = command.key();
        let previous = configured_channel_map(&self.channels);
        let mut stopped = true;
        if !command.enable {
            // Publication has already cancelled this particular lifetime.
            let Some(index) = self.channels.iter().position(|entry| {
                composite_channel_key(entry.channel.name(), entry.alias.as_deref()) == key
            }) else {
                // A failed activation has already removed the unready task.
                // Disabling its saved setting must still be recoverable.
                command
                    .receipt
                    .complete(!owner.installed.lock().contains_key(&key));
                return;
            };
            let old = self.channels.remove(index);
            stopped = self.listeners.retire(&key).await;
            if command.family == "telegram" {
                let _ = old.channel.stop_typing("").await;
            }
        }
        let mut staged = None;
        if command.enable {
            let config = self.authority.snapshot_config();
            let Some(entry) = self.construct(&config, &command.family, &command.alias) else {
                command.receipt.complete(false);
                return;
            };
            let permit = Self::start(&mut self.listeners, &entry, &routes.ingress, &config);
            // Readiness may need the writer lock (e.g. Telegram rotation
            // registration). Wait for real receive health before exposing
            // sender maps, and buffer inbound work behind this lifetime.
            if !ready(entry.channel.as_ref(), cancel).await {
                self.listeners.retire(&key).await;
                command.receipt.complete(false);
                return;
            }
            staged = Some((entry, permit));
        }
        let _writer = tokio::select! {
            biased;
            _=cancel.cancelled()=>return,
            guard=self.authority.lock_config_writer()=>guard,
        };
        let config = self.authority.snapshot_config();
        if cancel.is_cancelled()
            || enabled(&config, &command.family, &command.alias) != Some(command.enable)
        {
            drop(_writer);
            if command.enable {
                self.listeners.retire(&key).await;
            }
            command.receipt.complete(false);
            return;
        }
        let admit = staged.map(|(entry, permit)| {
            self.channels.push(entry);
            permit
        });
        let labels: Vec<_> = self
            .channels
            .iter()
            .map(|entry| composite_channel_key(entry.channel.name(), entry.alias.as_deref()))
            .collect();
        let owners = build_owner_by_channel_key(&config, &enabled_agent_aliases(&config), &labels);
        let (available, lease) = publish_cron_channel_registry(&self.channels);
        self.registry = Some(lease);
        self.authority.refresh_local_listener_handles(|alias| {
            (
                channel_map_for_agent(&config, alias, &previous),
                channel_map_for_agent(&config, alias, &available),
            )
        });
        for handle in &self.handles {
            let mut map = handle.write();
            map.retain(|key, ch| !previous.get(key).is_some_and(|old| Arc::ptr_eq(old, ch)));
            for (name, ch) in available.iter() {
                map.entry(name.clone()).or_insert_with(|| ch.clone());
            }
        }
        // Keep active turns on their original Arcs, including their old
        // sender guard. Only subsequent admissions see the replacement.
        // Only a newly created alias needs new constructor settings.
        // Every channel context was built from the same startup config.
        let updated = self.router.by_agent.values().next().and_then(|ctx| {
            let snapshot = &ctx.prompt_config;
            if enabled(snapshot, &command.family, &command.alias).is_some() {
                return None;
            }
            let mut config_for_turn = snapshot.as_ref().clone();
            match command.family.as_str() {
                "telegram" => {
                    config_for_turn.channels.telegram.insert(
                        command.alias.clone(),
                        config.channels.telegram.get(&command.alias)?.clone(),
                    );
                }
                "slack" => {
                    config_for_turn.channels.slack.insert(
                        command.alias.clone(),
                        config.channels.slack.get(&command.alias)?.clone(),
                    );
                }
                _ => return None,
            }
            Some(Arc::new(config_for_turn))
        });
        for ctx in Arc::make_mut(&mut self.router.by_agent).values_mut() {
            let ctx = Arc::make_mut(ctx);
            ctx.channels_by_name = available.clone();
            if let Some(config) = updated.as_ref() {
                ctx.prompt_config = config.clone();
            }
        }
        self.router.owner_by_channel_key = Arc::new(owners);
        self.publish_bindings();
        routes.routes.send_replace(self.router.clone());
        owner.bind(&self.listeners);
        let active = admit.is_none_or(|permit| permit.send(()).is_ok());
        command.receipt.complete(stopped && active);
    }

    pub(super) async fn shutdown(self) {
        self.listeners.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};

    struct TestListener(AtomicBool);
    impl Attributable for TestListener {
        fn alias(&self) -> &str {
            "demo"
        }
        fn role(&self) -> Role {
            Role::Channel(ChannelKind::Telegram)
        }
    }
    #[async_trait::async_trait]
    impl zeroclaw_api::channel::Channel for TestListener {
        fn name(&self) -> &str {
            "telegram"
        }
        async fn send(&self, _: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn listen(&self, _: mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
            Ok(())
        }
        fn listener_health(&self) -> Option<ListenerHealth> {
            Some(if self.0.load(Ordering::Relaxed) {
                ListenerHealth::Healthy
            } else {
                ListenerHealth::Unhealthy
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_requires_receive_health_and_never_acknowledges_retirement() {
        let candidate = TestListener(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let retry = async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            candidate.0.store(true, Ordering::Relaxed);
        };
        let (ok, ()) = tokio::join!(ready(&candidate, &cancel), retry);
        assert!(ok);
        candidate.0.store(false, Ordering::Relaxed);
        assert!(!ready(&candidate, &cancel).await);
        cancel.cancel();
        candidate.0.store(true, Ordering::Relaxed);
        assert!(!ready(&candidate, &cancel).await);
    }

    #[cfg(feature = "channel-telegram")]
    #[tokio::test]
    async fn first_listener_refuses_missing_model_before_probe_or_publication() {
        let (owner, mut commands) = Owner::new(CancellationToken::new());
        let mut old = Config::default();
        old.agents.clear();
        old.channels
            .telegram
            .insert("demo".into(), Default::default());
        let mut new = old.clone();
        new.channels.telegram.get_mut("demo").unwrap().enabled = true;
        let path = ["channels", "telegram", "demo", "enabled"].map(String::from);
        for _ in 0..2 {
            assert!(matches!(
                owner.prepare(&old, &new, &path).await,
                Err("First listener requires configured model providers for enabled agents")
            ));
            assert!(commands.try_recv().is_err());
            assert_eq!(owner.transition.available_permits(), 1);
        }
    }

    #[cfg(feature = "channel-telegram")]
    #[test]
    fn candidate_must_have_one_enabled_owner_or_use_legacy_fallback() {
        let mut a = Config::default();
        a.channels
            .telegram
            .insert("team".into(), Default::default());
        let mut b = a.clone();
        b.channels.telegram.get_mut("team").unwrap().enabled = true;
        assert!(eligible(&a, &b, "telegram", "team"));
        assert!(!eligible(&a, &b, "telegram", "nested.key"));
        assert!(!eligible(&a, &b, "discord", "team"));
        let agent = zeroclaw_config::schema::AliasedAgentConfig {
            enabled: true,
            channels: vec![zeroclaw_config::providers::ChannelRef::new(
                "telegram.team".to_owned(),
            )],
            ..Default::default()
        };
        b.agents.insert("worker".into(), agent.clone());
        assert!(eligible(&a, &b, "telegram", "team"));
        b.agents.insert("extra".into(), agent);
        assert!(!eligible(&a, &b, "telegram", "team"));
    }
}

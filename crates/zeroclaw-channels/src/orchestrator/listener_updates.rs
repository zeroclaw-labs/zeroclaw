//! One control queue per installed channel supervisor. Only a single
//! verified alias transition can own the queue until it is acknowledged.
use super::{
    ActiveChannelAliases, Config, ConfiguredChannel, ListenerTasks, composite_channel_key,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::channel::ListenerHealth;
use zeroclaw_runtime::live_config_authority::{ListenerOwner, ListenerReceipt, PreparedListener};

/// Telegram and Slack channels that are off in the daemon's current config. A
/// scheduled job, a heartbeat or a running turn keeps the config it started
/// from, where one of them may still be on.
static TURNED_OFF: parking_lot::RwLock<BTreeSet<String>> =
    parking_lot::RwLock::new(BTreeSet::new());

pub(super) fn is_turned_off(key: &str) -> bool {
    TURNED_OFF.read().contains(key)
}

/// Take the switches from the config a supervisor starts with.
pub(super) fn read_switches(config: &Config) {
    *TURNED_OFF.write() = config
        .channels_by_alias()
        .iter()
        .filter(|info| matches!(info.channel_type.as_str(), "telegram" | "slack") && !info.enabled)
        .map(|info| composite_channel_key(&info.channel_type, Some(&info.alias)))
        .collect();
}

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
            if enable {
                TURNED_OFF.write().remove(&key);
            } else {
                TURNED_OFF.write().insert(key);
            }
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
        // An agent saved since this supervisor started isn't running in it.
        // It can own channels after the reload.
        let mut agents = enabled_agent_aliases(&config);
        agents.retain(|alias| self.router.by_agent.contains_key(alias));
        let owners = build_owner_by_channel_key(&config, &agents, &labels);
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

    /// A running supervisor with two Telegram bots, `kept` and `switched`, on
    /// a loopback server that records the path of each request. It stands in for
    /// the Bot API and for the model provider.
    #[cfg(feature = "channel-telegram")]
    struct Bots {
        authority: LiveConfigAuthority,
        /// The config the daemon started with. A scheduled job keeps it.
        started_with: Config,
        requests: Arc<parking_lot::Mutex<Vec<String>>>,
        /// The bot whose next poll returns a message.
        messaged: Arc<parking_lot::Mutex<Option<&'static str>>>,
        cancel: CancellationToken,
        channels: tokio::task::JoinHandle<anyhow::Result<()>>,
        _server: wiremock::MockServer,
        _dir: tempfile::TempDir,
    }

    #[cfg(feature = "channel-telegram")]
    impl Bots {
        /// Both bots are enabled and owned by the agent `worker`, unless
        /// `adjust` says otherwise.
        async fn start(adjust: impl FnOnce(&mut Config)) -> Self {
            use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
            use zeroclaw_config::schema::{AliasedAgentConfig, CustomModelProviderConfig};

            let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let messaged = Arc::new(parking_lot::Mutex::new(None::<&'static str>));
            let server = MockServer::start().await;
            let (seen, waiting) = (requests.clone(), messaged.clone());
            Mock::given(any())
                .respond_with(move |request: &Request| {
                    let path = request.url.path();
                    let body: serde_json::Value = request.body_json().unwrap_or_default();
                    // A listener's first poll asks for an answer at once. The
                    // listener isn't ready until it gets one.
                    let first = path.ends_with("/getUpdates") && body["timeout"] == 0;
                    let (note, delay) = if first { ("?first", 500) } else { ("", 20) };
                    seen.lock().push(format!("{path}{note}"));
                    let result = if path.ends_with("/getUpdates") {
                        let bot = waiting
                            .lock()
                            .take_if(|bot| path.contains(&format!(":{bot}/")));
                        let update = |_| {
                            serde_json::json!([{"update_id": 1, "message": {
                                "message_id": 1,
                                "from": {"id": 7, "username": "alice"},
                                "chat": {"id": 7, "type": "private"},
                                "text": "hello",
                            }}])
                        };
                        bot.map_or(serde_json::json!([]), update)
                    } else {
                        let id = if path.contains(":kept/") { 41 } else { 42 };
                        serde_json::json!({"id": id, "is_bot": true, "message_id": 1})
                    };
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(delay))
                        .set_body_json(serde_json::json!({"ok": true, "result": result}))
                })
                .mount(&server)
                .await;

            let dir = tempfile::tempdir().unwrap();
            let mut config = Config {
                config_path: dir.path().join("config.toml"),
                data_dir: dir.path().join("data"),
                ..Config::default()
            };
            config.memory.backend = "none".into();
            config.channels.session_persistence = false;
            let mut provider = CustomModelProviderConfig::default();
            provider.base.uri = Some(format!("{}/v1", server.uri()));
            provider.base.model = Some("fixture".into());
            config
                .providers
                .models
                .custom
                .insert("local".into(), provider);
            config
                .risk_profiles
                .insert("default".into(), Default::default());
            config
                .runtime_profiles
                .insert("default".into(), Default::default());
            config.agents.clear();
            config.agents.insert(
                "worker".into(),
                AliasedAgentConfig {
                    enabled: true,
                    model_provider: "custom.local".into(),
                    risk_profile: "default".into(),
                    runtime_profile: "default".into(),
                    channels: ["telegram.kept", "telegram.switched"]
                        .map(zeroclaw_config::providers::ChannelRef::new)
                        .into(),
                    ..Default::default()
                },
            );
            for (alias, bot_token) in [("kept", "41:kept"), ("switched", "42:switched")] {
                config.channels.telegram.insert(
                    alias.into(),
                    zeroclaw_config::schema::TelegramConfig {
                        enabled: true,
                        bot_token: bot_token.into(),
                        api_base_url: server.uri(),
                        ..Default::default()
                    },
                );
            }
            adjust(&mut config);

            let authority = LiveConfigAuthority::for_tests(config);
            let cancel = CancellationToken::new();
            let (daemon, stop) = (authority.clone(), cancel.clone());
            let channels = zeroclaw_spawn::spawn!(async move {
                Box::pin(super::super::start_channels_with_authority(
                    daemon, None, stop, None, None, None,
                ))
                .await
            });
            Self {
                started_with: authority.snapshot_config(),
                authority,
                requests,
                messaged,
                cancel,
                channels,
                _server: server,
                _dir: dir,
            }
        }

        /// How often `alias` called `method`.
        fn count(&self, alias: &str, method: &str) -> usize {
            let end = format!(":{alias}/{method}");
            self.requests
                .lock()
                .iter()
                .filter(|path| path.ends_with(&end))
                .count()
        }

        /// Wait until `alias` has polled `more` times from now.
        async fn polls(&self, alias: &str, more: usize) {
            let target = self.count(alias, "getUpdates") + more;
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                while self.count(alias, "getUpdates") < target {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{alias} stopped polling"));
        }

        /// Save the switch as a config writer does.
        async fn save(&self, alias: &str, enabled: bool) {
            let mut commit = self.authority.begin_config_commit().await.unwrap();
            let current = commit.current_config();
            let mut next = current.clone();
            next.channels.telegram.get_mut(alias).unwrap().enabled = enabled;
            let install = commit
                .prepare_channel_update(&current, &next)
                .await
                .unwrap()
                .expect("the supervisor takes the change");
            commit
                .publish(commit.next_revision().unwrap(), next)
                .unwrap();
            install();
        }

        /// Wait until the supervisor has followed the saved switch.
        async fn applied(&self) {
            use zeroclaw_runtime::config_application::ConfigApplicationOutcome;

            let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                loop {
                    let status = self.authority.application_status();
                    let of_a_channel = status.records.iter().find(|r| r.path[0] == "channels");
                    let outcome = of_a_channel.unwrap().outcome;
                    if outcome != ConfigApplicationOutcome::Pending {
                        return outcome;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the supervisor never answered");
            assert_eq!(outcome, ConfigApplicationOutcome::AppliedLive);
        }

        /// Deliver as a job that started with the daemon.
        async fn deliver(&self, alias: &str) -> anyhow::Result<()> {
            super::super::deliver_announcement(
                &self.started_with,
                &format!("telegram.{alias}"),
                "100",
                None,
                zeroclaw_api::channel::LinkUnfurl::default(),
                "hi",
            )
            .await
        }

        async fn stop(self) {
            self.cancel.cancel();
            self.channels.await.unwrap().unwrap();
        }
    }

    #[cfg(feature = "channel-telegram")]
    #[tokio::test]
    async fn one_listener_is_turned_off_and_on_while_its_sibling_polls() {
        use super::super::tests::{CronChannelRegistryRestore, STARTUP_REGISTRY_TEST_LOCK};

        let _serial = STARTUP_REGISTRY_TEST_LOCK.lock().await;
        let previous = super::super::CRON_CHANNEL_REGISTRY.read().unwrap().clone();
        let _restore = CronChannelRegistryRestore(previous);
        let bots = Bots::start(|_| {}).await;
        bots.polls("kept", 1).await;
        bots.polls("switched", 1).await;

        let handle = super::super::live_channel_map()["telegram.switched"].clone();
        assert!(handle.supports_outbound_send());
        bots.save("switched", false).await;
        // Saved means off, before the supervisor has followed.
        assert!(!handle.supports_outbound_send());
        bots.applied().await;
        // A poll sent just before the switch may still be recorded.
        bots.polls("kept", 3).await;
        let polled = bots.count("switched", "getUpdates");
        bots.polls("kept", 10).await;
        assert_eq!(bots.count("switched", "getUpdates"), polled);
        let refused = bots.deliver("switched").await.unwrap_err().to_string();
        assert!(
            refused.contains("[channels.telegram.switched] is disabled"),
            "{refused}"
        );
        assert_eq!(bots.count("switched", "sendMessage"), 0);
        bots.deliver("kept").await.unwrap();
        assert_eq!(bots.count("kept", "sendMessage"), 1);

        bots.save("switched", true).await;
        // The switch counts from here on, while the listener is starting.
        bots.deliver("switched").await.unwrap();
        bots.applied().await;
        bots.polls("switched", 1).await;
        bots.deliver("switched").await.unwrap();
        assert_eq!(bots.count("switched", "sendMessage"), 2);
        assert_eq!(bots.count("switched", "getUpdates?first"), 2);
        assert_eq!(bots.count("kept", "getUpdates?first"), 1, "restarted");
        bots.stop().await;
    }

    /// While no agent lists a channel, the first enabled agent answers on all of
    /// them. A switch must not hand them to one that only the reload will start.
    #[cfg(feature = "channel-telegram")]
    #[tokio::test]
    async fn a_switch_leaves_unlisted_channels_with_the_running_agent() {
        use super::super::tests::{CronChannelRegistryRestore, STARTUP_REGISTRY_TEST_LOCK};
        use zeroclaw_config::multi_agent::{PeerGroupConfig, PeerUsername};

        let _serial = STARTUP_REGISTRY_TEST_LOCK.lock().await;
        let previous = super::super::CRON_CHANNEL_REGISTRY.read().unwrap().clone();
        let _restore = CronChannelRegistryRestore(previous);
        let bots = Bots::start(|config| {
            config.agents.get_mut("worker").unwrap().channels.clear();
            config.peer_groups.insert(
                "anyone".into(),
                PeerGroupConfig {
                    channel: "telegram".into(),
                    external_peers: vec![PeerUsername::new("*")],
                    ..Default::default()
                },
            );
        })
        .await;
        bots.polls("kept", 1).await;

        let commit = bots.authority.begin_config_commit().await.unwrap();
        let mut next = commit.current_config();
        let added = next.agents["worker"].clone();
        next.agents.insert("added".into(), added);
        commit
            .publish(commit.next_revision().unwrap(), next)
            .unwrap();
        drop(commit);
        bots.save("switched", false).await;
        bots.applied().await;

        // The start-up only fetches the model list. An agent asks for a chat.
        let asked = |path: &String| path.ends_with("/chat/completions");
        assert!(!bots.requests.lock().iter().any(asked));
        *bots.messaged.lock() = Some("kept");
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !bots.requests.lock().iter().any(asked) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("no agent took the message");
        bots.stop().await;
    }

    /// The next daemon generation reads the saved config, so the switch in it
    /// decides, also for an instance that no agent owns.
    #[cfg(feature = "channel-telegram")]
    #[tokio::test]
    async fn a_reload_replaces_the_switches_changed_before_it() {
        use super::super::tests::{CronChannelRegistryRestore, STARTUP_REGISTRY_TEST_LOCK};

        let _serial = STARTUP_REGISTRY_TEST_LOCK.lock().await;
        let previous = super::super::CRON_CHANNEL_REGISTRY.read().unwrap().clone();
        let _restore = CronChannelRegistryRestore(previous);
        let bots = Bots::start(|_| {}).await;
        bots.polls("switched", 1).await;
        bots.save("switched", false).await;
        bots.applied().await;
        bots.stop().await;

        let bots = Bots::start(|config| {
            let worker = config.agents.get_mut("worker").unwrap();
            worker
                .channels
                .retain(|bot| bot.as_str() == "telegram.kept");
        })
        .await;
        bots.polls("kept", 1).await;
        assert_eq!(bots.count("switched", "getUpdates?first"), 0);
        bots.deliver("switched").await.unwrap();
        assert_eq!(bots.count("switched", "sendMessage"), 1);
        bots.stop().await;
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

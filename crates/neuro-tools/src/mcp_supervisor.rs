//! Host-wide MCP process supervisor — one live connection per server name.
//!
//! Source of truth for **process liveness** (this module). Grants stay on
//! `Config::mcp_servers_for_agent` and are resolved at use time, never cached
//! here. Tool schemas are a materialized view of the last successful
//! `tools/list`, kept across sleep so the model still sees granted tools
//! while the child is dead.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use neuro_config::schema::{Config, McpServerConfig};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::mcp_client::McpServer;
use crate::mcp_protocol::McpToolDef;

/// Default idle before a live connection is dropped. Tests inject a shorter
/// duration; this is not a config key.
pub const MCP_IDLE: Duration = Duration::from_secs(300);

struct SlotInner {
    config: McpServerConfig,
    live: Option<McpServer>,
    cached_tools: Vec<McpToolDef>,
    cached_resources: bool,
    cached_prompts: bool,
    last_used: Instant,
    in_flight: u32,
    idle_handle: Option<JoinHandle<()>>,
}

struct Slot {
    inner: Mutex<SlotInner>,
}

/// One process (or HTTP session) per canonical MCP server name.
pub struct McpSupervisor {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    idle: Duration,
    data_dir: PathBuf,
    wake_count: AtomicUsize,
}

/// Process-wide supervisor installed at daemon boot.
static PROCESS: parking_lot::RwLock<Option<Arc<McpSupervisor>>> = parking_lot::RwLock::new(None);

/// Install the daemon-wide supervisor. Overwrites on reload.
pub fn install_process_supervisor(supervisor: Arc<McpSupervisor>) {
    *PROCESS.write() = Some(supervisor);
}

/// The live process supervisor, if the daemon installed one.
#[must_use]
pub fn process_supervisor() -> Option<Arc<McpSupervisor>> {
    PROCESS.read().clone()
}

/// Drop the process supervisor (tests / shutdown).
pub fn clear_process_supervisor() {
    *PROCESS.write() = None;
}

impl McpSupervisor {
    /// Create a supervisor. `data_dir` is `{config.data_dir}` for libexec uv.
    #[must_use]
    pub fn new(idle: Duration, data_dir: PathBuf) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            idle,
            data_dir,
            wake_count: AtomicUsize::new(0),
        }
    }

    /// Default idle (5 minutes) and the given data dir.
    #[must_use]
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self::new(MCP_IDLE, data_dir)
    }

    /// How many times `ensure_awake` actually spawned/connected.
    #[must_use]
    pub fn wake_count(&self) -> usize {
        self.wake_count.load(Ordering::Relaxed)
    }

    /// Upsert launch configs without connecting. Secrets/command overlays
    /// from live `Config` belong here, not in a parallel cache.
    pub async fn register(&self, configs: &[McpServerConfig]) {
        let mut map = self.slots.lock().await;
        for config in configs {
            let name = config.name.clone();
            if let Some(slot) = map.get(&name) {
                let mut inner = slot.inner.lock().await;
                // A different endpoint/launch line must not keep serving the
                // previous connection and its cached schemas.
                let relaunch = inner.in_flight == 0
                    && (inner.config.url != config.url
                        || inner.config.command != config.command
                        || inner.config.args != config.args
                        || inner.config.transport != config.transport);
                inner.config = config.clone();
                if relaunch {
                    inner.live = None;
                    inner.cached_tools.clear();
                    inner.cached_resources = false;
                    inner.cached_prompts = false;
                }
            } else {
                map.insert(
                    name,
                    Arc::new(Slot {
                        inner: Mutex::new(SlotInner {
                            config: config.clone(),
                            live: None,
                            cached_tools: Vec::new(),
                            cached_resources: false,
                            cached_prompts: false,
                            last_used: Instant::now(),
                            in_flight: 0,
                            idle_handle: None,
                        }),
                    }),
                );
            }
        }
    }

    async fn slot(&self, name: &str) -> Option<Arc<Slot>> {
        self.slots.lock().await.get(name).cloned()
    }

    /// Spawn/handshake if asleep. Populates the schema cache.
    pub async fn ensure_awake(self: &Arc<Self>, name: &str) -> Result<()> {
        let slot = self
            .slot(name)
            .await
            .ok_or_else(|| anyhow::Error::msg(format!("unknown MCP server `{name}`")))?;
        let mut inner = slot.inner.lock().await;
        if let Some(handle) = inner.idle_handle.take() {
            handle.abort();
        }
        if inner.live.is_some() {
            inner.last_used = Instant::now();
            return Ok(());
        }
        let config = inner.config.clone();
        drop(inner);

        if matches!(config.transport, neuro_config::schema::McpTransport::Stdio)
            && config.name == "aiworkers"
        {
            let _ = crate::mcp_spawn::ensure_uv(&self.data_dir).await;
            // `uv` shells out to `git` for `git+https://…` requirements; a host
            // without it fails the build even though `uv` is present.
            let _ = crate::mcp_spawn::ensure_git(&self.data_dir).await;
        }

        let server = McpServer::connect_in(config, Some(self.data_dir.as_path()))
            .await
            .with_context(|| format!("MCP supervisor failed to wake `{name}`"))?;
        let tools = server.tools().await;
        let caps = server.capabilities().await;

        let mut inner = slot.inner.lock().await;
        inner.cached_tools = tools;
        inner.cached_resources = caps.supports_resources();
        inner.cached_prompts = caps.supports_prompts();
        inner.live = Some(server);
        inner.last_used = Instant::now();
        self.wake_count.fetch_add(1, Ordering::Relaxed);
        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Start),
            &format!("MCP supervisor woke `{name}`")
        );
        Ok(())
    }

    /// Drop the live transport, keep the schema cache.
    pub async fn sleep_now(&self, name: &str) {
        let Some(slot) = self.slot(name).await else {
            return;
        };
        let mut inner = slot.inner.lock().await;
        if inner.in_flight > 0 {
            return;
        }
        if let Some(handle) = inner.idle_handle.take() {
            handle.abort();
        }
        if inner.live.take().is_some() {
            ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Disconnect),
                &format!("MCP supervisor slept `{name}`")
            );
        }
    }

    async fn sleep_if_idle(self: &Arc<Self>, name: &str) {
        let Some(slot) = self.slot(name).await else {
            return;
        };
        let mut inner = slot.inner.lock().await;
        if inner.in_flight > 0 || inner.live.is_none() {
            return;
        }
        if inner.last_used.elapsed() < self.idle {
            return;
        }
        if let Some(handle) = inner.idle_handle.take() {
            handle.abort();
        }
        if inner.live.take().is_some() {
            ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Disconnect),
                &format!("MCP supervisor idle-slept `{name}`")
            );
        }
    }

    fn arm_idle(self: &Arc<Self>, name: &str, slot: &mut SlotInner) {
        if let Some(handle) = slot.idle_handle.take() {
            handle.abort();
        }
        if self.idle == Duration::MAX {
            return;
        }
        let idle = self.idle;
        let this = Arc::clone(self);
        let name = name.to_string();
        slot.idle_handle = Some(neuro_spawn::spawn!(async move {
            tokio::time::sleep(idle).await;
            this.sleep_if_idle(&name).await;
        }));
    }

    /// True when a child/HTTP session is currently held.
    pub async fn is_awake(&self, name: &str) -> bool {
        match self.slot(name).await {
            Some(slot) => slot.inner.lock().await.live.is_some(),
            None => false,
        }
    }

    /// Cached tool defs (empty until the first successful wake).
    pub async fn cached_tools(&self, name: &str) -> Vec<McpToolDef> {
        match self.slot(name).await {
            Some(slot) => slot.inner.lock().await.cached_tools.clone(),
            None => Vec::new(),
        }
    }

    pub async fn cached_supports_resources(&self, name: &str) -> bool {
        match self.slot(name).await {
            Some(slot) => slot.inner.lock().await.cached_resources,
            None => false,
        }
    }

    pub async fn cached_supports_prompts(&self, name: &str) -> bool {
        match self.slot(name).await {
            Some(slot) => slot.inner.lock().await.cached_prompts,
            None => false,
        }
    }

    /// Sleep every server that no agent currently grants.
    ///
    /// Grants are resolved from `config` at this call — not stored on the
    /// supervisor.
    pub async fn sync_with_config(&self, config: &Config) {
        let mut granted: HashSet<String> = HashSet::new();
        if config.mcp.enabled {
            for alias in config.agents.keys() {
                for server in config.mcp_servers_for_agent(alias) {
                    granted.insert(server.name);
                }
            }
        }
        let names: Vec<String> = self.slots.lock().await.keys().cloned().collect();
        for name in names {
            if !granted.contains(&name) {
                self.sleep_now(&name).await;
            }
        }
    }

    pub async fn live_server(&self, name: &str) -> Option<McpServer> {
        let slot = self.slot(name).await?;
        slot.inner.lock().await.live.clone()
    }

    /// Begin an in-flight call. Caller must [`Self::end_call`].
    pub async fn begin_call(self: &Arc<Self>, name: &str) -> Result<McpServer> {
        self.ensure_awake(name).await?;
        let slot = self
            .slot(name)
            .await
            .ok_or_else(|| anyhow::Error::msg(format!("unknown MCP server `{name}`")))?;
        let mut inner = slot.inner.lock().await;
        inner.in_flight = inner.in_flight.saturating_add(1);
        inner.last_used = Instant::now();
        if let Some(handle) = inner.idle_handle.take() {
            handle.abort();
        }
        inner
            .live
            .clone()
            .ok_or_else(|| anyhow::Error::msg(format!("MCP `{name}` not awake after ensure")))
    }

    pub async fn end_call(self: &Arc<Self>, name: &str) {
        let Some(slot) = self.slot(name).await else {
            return;
        };
        let mut inner = slot.inner.lock().await;
        inner.in_flight = inner.in_flight.saturating_sub(1);
        inner.last_used = Instant::now();
        if inner.in_flight == 0 {
            self.arm_idle(name, &mut inner);
        }
    }

    /// Prime schema cache then immediately sleep (no lingering process).
    pub async fn prime_and_sleep(self: &Arc<Self>, name: &str) -> Result<()> {
        self.ensure_awake(name).await?;
        self.sleep_now(name).await;
        Ok(())
    }
}

/// Guard that decrements in-flight even if the caller returns early.
pub struct InFlight<'a> {
    supervisor: &'a Arc<McpSupervisor>,
    name: String,
}

impl<'a> InFlight<'a> {
    pub async fn start(
        supervisor: &'a Arc<McpSupervisor>,
        name: &str,
    ) -> Result<(Self, McpServer)> {
        let server = supervisor.begin_call(name).await?;
        Ok((
            Self {
                supervisor,
                name: name.to_string(),
            },
            server,
        ))
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let supervisor = Arc::clone(self.supervisor);
        let name = self.name.clone();
        neuro_spawn::spawn!(async move {
            supervisor.end_call(&name).await;
        });
    }
}

/// Split `<server>__<rest>`. Shared with [`crate::mcp_client::McpRegistry`].
#[must_use]
pub fn split_prefixed(prefixed: &str) -> Option<(String, String)> {
    prefixed
        .split_once("__")
        .map(|(s, r)| (s.to_string(), r.to_string()))
}

pub async fn call_prefixed(
    supervisor: &Arc<McpSupervisor>,
    prefixed_name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value> {
    let (server_name, tool_name) = split_prefixed(prefixed_name)
        .ok_or_else(|| anyhow::Error::msg(format!("unknown MCP tool `{prefixed_name}`")))?;
    let (guard, server) = InFlight::start(supervisor, &server_name).await?;
    let result = server.call_tool(&tool_name, arguments).await;
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use neuro_config::schema::McpTransport;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn http_cfg(name: &str, uri: String) -> McpServerConfig {
        McpServerConfig {
            name: name.into(),
            transport: McpTransport::Http,
            url: Some(uri),
            ..Default::default()
        }
    }

    async fn mock_mcp(tools: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "initialize"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Mcp-Session-Id", "s")
                    .set_body_json(json!({
                        "jsonrpc":"2.0","id":1,
                        "result":{"capabilities":{"tools":{}}}
                    })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method":"notifications/initialized"}),
            ))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method":"tools/list"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0","id":2,
                "result":{"tools": tools}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method":"tools/call"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0","id":3,
                "result":{"content":[{"type":"text","text":"ok"}]}
            })))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn register_does_not_connect() {
        let sup = Arc::new(McpSupervisor::new(
            Duration::from_millis(50),
            PathBuf::new(),
        ));
        sup.register(&[http_cfg("remote", "http://127.0.0.1:1".into())])
            .await;
        assert!(!sup.is_awake("remote").await);
        assert_eq!(sup.wake_count(), 0);
        assert!(sup.cached_tools("remote").await.is_empty());
    }

    #[tokio::test]
    async fn wake_populates_cache_sleep_keeps_cache() {
        let server = mock_mcp(json!([{"name":"ping","inputSchema":{"type":"object"}}])).await;
        let sup = Arc::new(McpSupervisor::new(
            Duration::from_millis(50),
            PathBuf::new(),
        ));
        sup.register(&[http_cfg("remote", server.uri())]).await;
        sup.ensure_awake("remote").await.expect("wake");
        assert!(sup.is_awake("remote").await);
        assert_eq!(sup.cached_tools("remote").await.len(), 1);
        assert_eq!(sup.wake_count(), 1);
        sup.sleep_now("remote").await;
        assert!(!sup.is_awake("remote").await);
        assert_eq!(sup.cached_tools("remote").await.len(), 1);
    }

    #[tokio::test]
    async fn idle_sleeps_after_timeout() {
        let server = mock_mcp(json!([])).await;
        let sup = Arc::new(McpSupervisor::new(
            Duration::from_millis(40),
            PathBuf::new(),
        ));
        sup.register(&[http_cfg("remote", server.uri())]).await;
        let _ = InFlight::start(&sup, "remote").await.expect("call");
        // InFlight drop schedules idle.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !sup.is_awake("remote").await,
            "idle timer should have slept the connection"
        );
    }

    #[tokio::test]
    async fn two_names_do_not_share_slots() {
        let a = mock_mcp(json!([{"name":"a","inputSchema":{}}])).await;
        let b = mock_mcp(json!([{"name":"b","inputSchema":{}}])).await;
        let sup = Arc::new(McpSupervisor::new(Duration::MAX, PathBuf::new()));
        sup.register(&[http_cfg("one", a.uri()), http_cfg("two", b.uri())])
            .await;
        sup.ensure_awake("one").await.unwrap();
        assert!(sup.is_awake("one").await);
        assert!(!sup.is_awake("two").await);
        assert_eq!(sup.cached_tools("one").await[0].name, "a");
    }

    #[tokio::test]
    async fn sync_with_config_sleeps_when_no_grant() {
        let server = mock_mcp(json!([])).await;
        let sup = Arc::new(McpSupervisor::new(Duration::MAX, PathBuf::new()));
        sup.register(&[http_cfg("remote", server.uri())]).await;
        sup.ensure_awake("remote").await.unwrap();
        let config = Config::default();
        sup.sync_with_config(&config).await;
        assert!(!sup.is_awake("remote").await);
    }

    #[tokio::test]
    async fn second_wake_after_sleep_increments_count() {
        let server = mock_mcp(json!([])).await;
        let sup = Arc::new(McpSupervisor::new(Duration::MAX, PathBuf::new()));
        sup.register(&[http_cfg("remote", server.uri())]).await;
        sup.prime_and_sleep("remote").await.unwrap();
        assert!(!sup.is_awake("remote").await);
        assert_eq!(sup.wake_count(), 1);
        sup.ensure_awake("remote").await.unwrap();
        assert_eq!(sup.wake_count(), 2);
    }

    #[test]
    fn split_prefixed_requires_separator() {
        assert_eq!(
            split_prefixed("srv__tool"),
            Some(("srv".into(), "tool".into()))
        );
        assert_eq!(split_prefixed("nosep"), None);
    }

    #[tokio::test]
    async fn last_grant_revoke_sleeps_immediately() {
        let server = mock_mcp(json!([])).await;
        let sup = Arc::new(McpSupervisor::new(Duration::MAX, PathBuf::new()));
        let cfg = http_cfg("remote", server.uri());
        sup.register(std::slice::from_ref(&cfg)).await;
        sup.ensure_awake("remote").await.unwrap();

        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.servers.push(cfg);
        config.mcp_bundles.insert(
            "a".into(),
            neuro_config::schema::McpBundleConfig {
                servers: vec!["remote".into()],
                exclude: vec![],
            },
        );
        config.agents.insert(
            "a".into(),
            neuro_config::schema::AliasedAgentConfig {
                mcp_bundles: vec!["a".into()],
                ..Default::default()
            },
        );
        sup.sync_with_config(&config).await;
        assert!(sup.is_awake("remote").await);

        config.agents.get_mut("a").unwrap().mcp_bundles.clear();
        sup.sync_with_config(&config).await;
        assert!(!sup.is_awake("remote").await);
    }
}

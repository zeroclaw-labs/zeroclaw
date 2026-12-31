//! A gateway generation owns one listening socket. Replacing only that
//! socket leaves the router, admitted requests, WebSockets, and drain alone.

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::live_config_authority::{
    GatewayPortActivation, GatewayPortOwner, only_gateway_port_changed,
};

/// The accept loop owns this guard. A concurrent status read or prepare
/// temporarily borrowing the slot must not hold the port open past shutdown.
pub(super) struct ServingPort(pub(super) Arc<GatewayListener>);

impl Drop for ServingPort {
    fn drop(&mut self) {
        drop(self.0.socket.lock().take());
    }
}

pub(super) struct GatewayListener {
    socket: Mutex<Option<TcpListener>>,
    changed: Notify,
    stopping: watch::Receiver<bool>,
    scope: MoveScope,
}

/// Where a gateway may take a new port without a reload. It keeps what the
/// gateway was started with, so a later edit to the host, the transport or the
/// prefix can't widen it.
struct MoveScope {
    eligible: bool,
    prefix: Option<String>,
}

impl MoveScope {
    fn new(installed: &Config, addr: SocketAddr, pinned: bool) -> Self {
        Self {
            eligible: !pinned
                && installed.gateway.port == addr.port()
                && supports_rebind(installed, addr),
            prefix: installed.gateway.path_prefix.clone(),
        }
    }

    fn allows(&self, candidate: &Config, addr: SocketAddr) -> bool {
        self.eligible
            && supports_rebind(candidate, addr)
            && candidate.gateway.path_prefix == self.prefix
    }
}

/// Where a starting gateway listens. One that couldn't bind has no listener to
/// move, so its next attempt takes a saved port under the rules of a live move.
/// Anything else that was saved waits for the reload.
pub(super) fn start_addr(
    installed: &Config,
    addr: SocketAddr,
    pinned: bool,
    saved: &Config,
) -> SocketAddr {
    if only_gateway_port_changed(installed, saved)
        && MoveScope::new(installed, addr, pinned).allows(saved, addr)
    {
        SocketAddr::new(addr.ip(), saved.gateway.port)
    } else {
        addr
    }
}

fn supports_rebind(config: &Config, addr: SocketAddr) -> bool {
    addr.ip().is_loopback()
        && config.gateway.port != 0
        && zeroclaw_infra::parse_gateway_bind_socket_addr(&config.gateway.host, addr.port())
            .is_ok_and(|configured| configured == addr)
        && !config.prop_is_env_overridden("gateway.port")
        && !config.gateway.tls.as_ref().is_some_and(|tls| tls.enabled)
        && config.tunnel.tunnel_provider == "none"
        && !config.security.webauthn.enabled
        && config.gateway.dashboard_sign_in.oidc.is_empty()
        && !config.claude_code_runner.enabled
}

impl GatewayListener {
    pub(super) fn new(
        listener: TcpListener,
        addr: SocketAddr,
        config: &Config,
        pinned: bool,
        stopping: watch::Receiver<bool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            socket: Mutex::new(Some(listener)),
            changed: Notify::new(),
            stopping,
            scope: MoveScope::new(config, addr, pinned),
        })
    }

    pub(super) async fn accept(
        &self,
        readiness: Option<&zeroclaw_runtime::daemon::GatewayReadinessReporter>,
    ) -> std::io::Result<(TcpStream, SocketAddr)> {
        loop {
            // poll_accept registers on the current socket. Re-arm on the new
            // socket even when no connection ever reaches the old listener.
            tokio::select! {
                biased;
                () = self.changed.notified() => {
                    // Report from the accept loop, outside config publication.
                    // Rapid updates may coalesce, so report the socket in use.
                    if let Some(reporter) = readiness {
                        let addr = self.socket.lock().as_ref().and_then(|s| s.local_addr().ok());
                        if let Some(addr) = addr {
                            reporter.report_ready(addr);
                        }
                    }
                }
                result = std::future::poll_fn(|cx| {
                    match self.socket.lock().as_ref() {
                        Some(listener) => listener.poll_accept(cx),
                        None => std::task::Poll::Ready(Err(std::io::ErrorKind::NotConnected.into())),
                    }
                }) => return result,
            }
        }
    }
}

impl GatewayPortOwner for GatewayListener {
    fn bound_port(&self) -> Option<u16> {
        self.socket
            .lock()
            .as_ref()?
            .local_addr()
            .ok()
            .map(|addr| addr.port())
    }

    fn prepare(self: Arc<Self>, candidate: &Config) -> Result<Option<GatewayPortActivation>> {
        let Some(active) = self
            .socket
            .lock()
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()?
        else {
            return Ok(None);
        };
        if !self.scope.allows(candidate, active) {
            return Ok(None);
        }
        ensure!(!*self.stopping.borrow(), "gateway listener is stopping");
        let destination = SocketAddr::new(active.ip(), candidate.gateway.port);
        if destination == active {
            // Reverting a queued change may select the socket we still own.
            // Never try to bind over it or acknowledge a retired listener.
            let owner = Arc::downgrade(&self);
            return Ok(Some(Box::new(move || {
                owner.upgrade().is_some_and(|current| {
                    !*current.stopping.borrow() && current.bound_port() == Some(active.port())
                })
            })));
        }
        // No DNS or outbound traffic. Bind, listen and register with Tokio
        // before persistence. Dropping the reservation releases it immediately.
        let socket = std::net::TcpListener::bind(destination)
            .context("cannot bind the requested gateway port")?;
        socket.set_nonblocking(true)?;
        let replacement = TcpListener::from_std(socket)?;
        ensure!(
            replacement.local_addr()? == destination,
            "gateway port mismatch"
        );
        let owner = Arc::downgrade(&self);
        Ok(Some(Box::new(move || {
            let Some(owner) = owner.upgrade() else {
                return false;
            };
            let stopping = owner.stopping.borrow();
            if *stopping {
                return false;
            }
            {
                let mut slot = owner.socket.lock();
                let Some(listener) = slot.as_mut() else {
                    return false;
                };
                *listener = replacement;
            }
            owner.changed.notify_one();
            true
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn fixture(pinned: bool) -> (Config, Arc<GatewayListener>, watch::Sender<bool>) {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let mut config = Config::default();
        config.gateway.host = addr.ip().to_string();
        config.gateway.port = addr.port();
        let (stop, rx) = watch::channel(false);
        let listener = GatewayListener::new(socket, addr, &config, pinned, rx);
        (config, listener, stop)
    }

    /// Settings that keep the gateway on its port until a reload.
    const RELOAD_ONLY: [&str; 9] = [
        "host",
        "tls",
        "port",
        "tunnel",
        "runner",
        "webauthn",
        "oidc",
        "environment",
        "prefix",
    ];

    fn change(config: &mut Config, setting: &str) {
        match setting {
            "host" => config.gateway.host = "127.0.0.2".into(),
            "tls" => {
                config.gateway.tls = Some(zeroclaw_config::schema::GatewayTlsConfig {
                    enabled: true,
                    ..Default::default()
                })
            }
            "port" => config.gateway.port = 0,
            "tunnel" => config.tunnel.tunnel_provider = "custom".into(),
            "runner" => config.claude_code_runner.enabled = true,
            "webauthn" => config.security.webauthn.enabled = true,
            "oidc" => config.gateway.dashboard_sign_in.oidc.push("local".into()),
            "environment" => {
                config.env_overridden_paths.insert("gateway.port".into());
            }
            "prefix" => config.gateway.path_prefix = Some("/other".into()),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn gateway_port_handoff_reselects_a_still_bound_port_without_rebinding() {
        let (config, listener, _stop) = fixture(false).await;
        let serving = ServingPort(listener.clone());
        let mut queued = config.clone();
        queued.gateway.port = 0;
        assert!(listener.clone().prepare(&queued).unwrap().is_none());
        let restore = listener.clone().prepare(&config).unwrap().unwrap();
        assert!(restore());
        assert_eq!(listener.bound_port(), Some(config.gateway.port));
        let stale = listener.clone().prepare(&config).unwrap().unwrap();
        drop(serving);
        assert!(!stale());
    }

    #[tokio::test]
    async fn gateway_port_handoff_only_accepts_the_installed_listener_scope() {
        let (config, listener, _stop) = fixture(false).await;
        let addr = listener
            .socket
            .lock()
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(supports_rebind(&config, addr));
        let mut public = config.clone();
        public.gateway.host = "0.0.0.0".into();
        assert!(!supports_rebind(&public, "0.0.0.0:7000".parse().unwrap()));
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let actual = other.local_addr().unwrap();
        let override_port =
            GatewayListener::new(other, actual, &config, false, listener.stopping.clone());
        assert!(override_port.prepare(&config).unwrap().is_none());
        for setting in RELOAD_ONLY {
            let mut edited = config.clone();
            change(&mut edited, setting);
            assert!(
                listener.clone().prepare(&edited).unwrap().is_none(),
                "{setting}"
            );
        }
        let (cli, pinned, _stop) = fixture(true).await;
        assert!(pinned.prepare(&cli).unwrap().is_none());
    }

    #[test]
    fn gateway_port_handoff_start_attempt_follows_the_live_move_rules() {
        let own = SocketAddr::from(([127, 0, 0, 1], 41000));
        let saved = SocketAddr::from(([127, 0, 0, 1], 41001));
        let save_port = |config: &Config| {
            let mut config = config.clone();
            config.gateway.port = saved.port();
            config
        };
        let mut config = Config::default();
        config.gateway.host = own.ip().to_string();
        config.gateway.port = own.port();
        assert_eq!(start_addr(&config, own, false, &config), own);
        assert_eq!(start_addr(&config, own, false, &save_port(&config)), saved);
        assert_eq!(start_addr(&config, own, true, &save_port(&config)), own);
        for setting in RELOAD_ONLY {
            let mut mixed = save_port(&config);
            change(&mut mixed, setting);
            assert_eq!(start_addr(&config, own, false, &mixed), own, "{setting}");
            // The same setting from the start, then only a port edit. A move
            // keeps the prefix, so only a change of it has to wait.
            let mut started = config.clone();
            change(&mut started, setting);
            let expected = if setting == "prefix" { saved } else { own };
            assert_eq!(
                start_addr(&started, own, false, &save_port(&started)),
                expected,
                "started with {setting}"
            );
            // Undoing it later can't make this gateway able to move.
            assert!(
                !MoveScope::new(&started, own, false).allows(&save_port(&config), own),
                "started with {setting}, since undone"
            );
        }
        let mut mixed = save_port(&config);
        mixed.gateway.require_pairing = !config.gateway.require_pairing;
        assert_eq!(start_addr(&config, own, false, &mixed), own);
        let everywhere = SocketAddr::from(([0, 0, 0, 0], own.port()));
        config.gateway.host = "0.0.0.0".into();
        assert_eq!(
            start_addr(&config, everywhere, false, &save_port(&config)),
            everywhere
        );
    }

    #[tokio::test]
    async fn gateway_port_handoff_releases_abandoned_and_retired_reservations() {
        let (mut candidate, listener, stop) = fixture(false).await;
        let old = listener
            .socket
            .lock()
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();
        let destination = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        candidate.gateway.port = destination.port();
        let abandoned = listener.clone().prepare(&candidate).unwrap().unwrap();
        assert!(TcpListener::bind(destination).await.is_err());
        drop(abandoned);
        assert!(TcpListener::bind(destination).await.is_ok());
        let cancelled = listener.clone().prepare(&candidate).unwrap().unwrap();
        stop.send(true).unwrap();
        assert!(!cancelled());
        assert!(listener.clone().prepare(&candidate).is_err());
        assert_eq!(listener.bound_port(), Some(old.port()));
        stop.send(false).unwrap();
        let retired = listener.clone().prepare(&candidate).unwrap().unwrap();
        drop(listener);
        assert!(!retired());
        assert!(TcpListener::bind(destination).await.is_ok());
        assert!(TcpListener::bind(old).await.is_ok());
    }

    #[tokio::test]
    async fn gateway_port_handoff_rearms_pending_accept_and_keeps_the_old_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut config, listener, _stop) = fixture(false).await;
        let old = listener
            .socket
            .lock()
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();
        let mut client = TcpStream::connect(old).await.unwrap();
        let (mut held, _) = listener.accept(None).await.unwrap();
        let serving = Arc::clone(&listener);
        let (ready, pending) = tokio::sync::oneshot::channel();
        let waiting = zeroclaw_spawn::spawn!(async move {
            let mut accept = std::pin::pin!(serving.accept(None));
            assert!(futures_util::poll!(accept.as_mut()).is_pending());
            ready.send(()).unwrap();
            accept.await
        });
        pending.await.unwrap();
        let destination = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        config.gateway.port = destination.port();
        let activate = listener.clone().prepare(&config).unwrap().unwrap();
        assert!(activate());
        let _new = TcpStream::connect(destination).await.unwrap();
        let (served, _) = tokio::time::timeout(std::time::Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(served.local_addr().unwrap(), destination);
        client.write_all(b"open").await.unwrap();
        let mut message = [0u8; 4];
        held.read_exact(&mut message).await.unwrap();
        assert_eq!(&message, b"open");
    }

    /// A connection outlives the listener that accepted it and keeps that port
    /// in use. On Linux, binding the port again needs address reuse on both the
    /// closed listener and the new one. `std` and Tokio set it everywhere
    /// except on Windows.
    #[tokio::test]
    async fn gateway_port_handoff_returns_to_a_port_with_an_open_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (original, listener, _stop) = fixture(false).await;
        let first = SocketAddr::from(([127, 0, 0, 1], original.gateway.port));
        let mut client = TcpStream::connect(first).await.unwrap();
        let (mut held, _) = listener.accept(None).await.unwrap();
        let mut moved = original.clone();
        moved.gateway.port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let leave = listener.clone().prepare(&moved).unwrap().unwrap();
        assert!(leave());
        assert_eq!(listener.bound_port(), Some(moved.gateway.port));
        // Control: the open connection blocks a new socket without that option.
        #[cfg(unix)]
        assert_eq!(
            tokio::net::TcpSocket::new_v4()
                .unwrap()
                .bind(first)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AddrInUse
        );
        let come_back = listener.clone().prepare(&original).unwrap().unwrap();
        assert!(come_back());
        assert_eq!(listener.bound_port(), Some(first.port()));
        let mut fresh = TcpStream::connect(first).await.unwrap();
        let (mut served, peer) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept(None))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(peer, fresh.local_addr().unwrap());
        assert_eq!(served.local_addr().unwrap(), first);
        // The connection from before both moves works, and so does the new one.
        for (near, far) in [(&mut client, &mut held), (&mut fresh, &mut served)] {
            let mut message = [0u8; 4];
            near.write_all(b"ping").await.unwrap();
            far.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"ping");
            far.write_all(b"pong").await.unwrap();
            near.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"pong");
        }
    }

    #[tokio::test]
    async fn gateway_port_handoff_scopes_and_retires_one_owner() {
        let (mut candidate, listener, _stop) = fixture(false).await;
        let authority = zeroclaw_runtime::LiveConfigAuthority::new(candidate.clone());
        authority.register_gateway_port(&listener).unwrap();
        let (other_config, other, _stop) = fixture(false).await;
        assert!(authority.register_gateway_port(&other).is_err());
        let writer = authority.begin_config_commit().await.unwrap();
        assert!(writer.prepare_gateway_port(&candidate).unwrap().is_none());
        candidate.gateway.port = other_config.gateway.port;
        candidate.gateway.request_timeout_secs += 1;
        assert!(writer.prepare_gateway_port(&candidate).unwrap().is_none());
        candidate.gateway.request_timeout_secs -= 1;
        drop(other);
        let activation = writer.prepare_gateway_port(&candidate).unwrap();
        let revision = writer.next_revision().unwrap();
        // The writer still has a live reference, but the accept loop
        // retired its port. It cannot resurrect or obstruct a successor.
        drop(ServingPort(Arc::clone(&listener)));
        assert!(writer.prepare_gateway_port(&candidate).unwrap().is_none());
        assert!(
            !writer
                .publish_with_gateway_port(revision, candidate, activation)
                .unwrap()
        );
        let status = authority.application_status();
        assert!(status.records.iter().any(|r| {
            r.path == ["gateway", "port"]
                && r.outcome
                    == zeroclaw_runtime::config_application::ConfigApplicationOutcome::Rejected
        }));
        assert_eq!(authority.bound_gateway_port(), None);
        let (_, replacement, _stop) = fixture(false).await;
        authority.register_gateway_port(&replacement).unwrap();
        assert_eq!(authority.bound_gateway_port(), replacement.bound_port());
        drop(writer);
        drop(replacement);
        let writer = authority.begin_config_commit().await.unwrap();
        let mut repair = writer.current_config();
        repair.gateway.port = 0;
        assert!(writer.prepare_gateway_port(&repair).unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gateway_port_handoff_local_rpc_refuses_busy_and_moves_on_retry() {
        use zeroclaw_runtime::rpc::{context::RpcContext, local, session::SessionStore};
        assert!(
            std::env::var_os("ZEROCLAW_SOCKET").is_none(),
            "ZEROCLAW_SOCKET would point this test at a live daemon; unset it"
        );
        let tmp = tempfile::tempdir().unwrap();
        let (mut config, listener, _stop) = fixture(false).await;
        config.config_path = tmp.path().join("config.toml");
        config.data_dir = tmp.path().to_owned();
        let authority = zeroclaw_runtime::LiveConfigAuthority::new(config.clone());
        authority.register_gateway_port(&listener).unwrap();
        let queue = Arc::new(zeroclaw_infra::session_queue::SessionActorQueue::new(
            4, 10, 60,
        ));
        let sessions = Arc::new(SessionStore::new(16, queue));
        let ctx = RpcContext::for_authority(&authority, sessions);
        let cancel = tokio_util::sync::CancellationToken::new();
        let shutting_down = cancel.clone();
        let server = zeroclaw_spawn::spawn!(async move {
            local::run_local_listener(ctx, shutting_down, Arc::default(), None).await
        });
        let socket = local::socket_path(&config);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !socket.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let busy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = busy.local_addr().unwrap().port();
        let edit = || {
            local::call_local(
                &config,
                "config/set",
                serde_json::json!({"prop":"gateway.port", "value": port.to_string()}),
            )
        };
        let before = authority.published_revision();
        let refusal = zeroclaw_runtime::i18n::get_required_cli_string_with_args(
            "gateway-port-unavailable",
            &[("port", &port.to_string())],
        );
        assert!(refusal.contains(&port.to_string()), "{refusal}");
        match edit().await.unwrap_err() {
            local::LocalRpcCallError::Remote { message, .. } => assert_eq!(message, refusal),
            other => panic!("the daemon must refuse the edit itself: {other}"),
        }
        assert_eq!(authority.published_revision(), before);
        assert_eq!(authority.bound_gateway_port(), Some(config.gateway.port));
        assert!(!config.config_path.exists());
        drop(busy);
        edit().await.unwrap();
        assert_eq!(authority.bound_gateway_port(), Some(port));
        assert_eq!(authority.live_handle().read().gateway.port, port);
        let saved: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config.config_path).unwrap()).unwrap();
        assert_eq!(saved["gateway"]["port"].as_integer(), Some(i64::from(port)));
        cancel.cancel();
        server.await.unwrap().unwrap();
    }
}

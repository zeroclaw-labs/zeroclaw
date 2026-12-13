//! Listener for the webapp channel: a plain-HTTP accept loop serving the
//! axum router, shaped after the gateway's loop but without its admission
//! machinery. Stops on the channel's cancellation token.
//!
//! TLS is terminated upstream: run the daemon on loopback behind a reverse
//! proxy, or on a network you trust. This listener speaks plain HTTP only.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Back off after a failed `accept()` instead of hot-spinning.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// Grace period for in-flight connections after cancellation; SSE streams
/// end on the same token, so this only bounds straggler requests.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);

/// Hard ceiling on simultaneously open connections. Reaping finished tasks
/// bounds bookkeeping, not live streams; without this anyone who can reach
/// the port can hold descriptors open without pairing.
const MAX_ACTIVE_CONNECTIONS: usize = 256;

/// Cap on how long a connection may spend sending its request headers: a
/// client that connects and stays silent would otherwise hold a slot until
/// shutdown. SSE bodies are unaffected because only header reads are timed.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling on simultaneously open connections from one remote peer address:
/// silent sockets from a single host cannot consume every global slot.
/// Loopback peers (a reverse proxy, or local tooling) collapse every real
/// client onto one address, so there the global cap is the ceiling.
const MAX_CONNECTIONS_PER_PEER: usize = 32;

/// Per-peer open-connection counters, keyed by source address. Entries are
/// removed when the last connection from an address closes, so a client with
/// many source addresses cannot grow the map for the listener's lifetime.
#[derive(Clone)]
struct PeerCounts(Arc<Mutex<HashMap<IpAddr, usize>>>);

/// Decrements a peer's counter when its task ends, removing the entry at
/// zero so bookkeeping does not outlive the peers it counted.
struct PeerGuard(PeerCounts, IpAddr);

impl Drop for PeerGuard {
    fn drop(&mut self) {
        let mut map = self.0.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(count) = map.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.1);
            }
        }
    }
}

/// Serve `app` on `listener` until `cancel` fires.
pub async fn serve(listener: TcpListener, app: Router, cancel: CancellationToken) -> Result<()> {
    let mut app = app.into_make_service_with_connect_info::<SocketAddr>();
    let mut connections: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let peer_counts = PeerCounts(Arc::new(Mutex::new(HashMap::new())));
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            accepted = listener.accept() => {
                let (tcp_stream, remote_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                .with_attrs(::serde_json::json!({"error": format!("{err}")})),
                            "webapp: accept() failed; backing off and continuing"
                        );
                        tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                        continue;
                    }
                };
                // Infallible in practice; a refusal just drops the connection.
                let svc = match tower::MakeService::<
                    SocketAddr,
                    hyper::Request<hyper::body::Incoming>,
                >::make_service(&mut app, remote_addr)
                .await
                {
                    Ok(svc) => svc,
                    Err(_) => continue,
                };
                // Release finished handles while accepting: an unauthenticated
                // client that only connects and drops must not grow this vec.
                connections.retain_mut(|task| !task.is_finished());
                if connections.len() >= MAX_ACTIVE_CONNECTIONS {
                    // Overload: refuse rather than grow without bound.
                    // Dropping the stream closes the connection before any
                    // bytes are served.
                    continue;
                }
                // Keyed by address, not socket: every connection carries a
                // distinct ephemeral source port, which would give each
                // attacker socket its own counter.
                // The address accept() already handed us: a second fallible
                // lookup would only add an error path that drops connections.
                let peer = remote_addr.ip();
                let mut map = peer_counts.0.lock().unwrap_or_else(|err| err.into_inner());
                let count = map.entry(peer).or_insert(0);
                *count += 1;
                if *count > MAX_CONNECTIONS_PER_PEER && !peer.is_loopback() {
                    *count -= 1;
                    if *count == 0 {
                        map.remove(&peer);
                    }
                    continue;
                }
                connections.push(spawn_connection(
                    svc,
                    tcp_stream,
                    cancel.clone(),
                    PeerGuard(peer_counts.clone(), peer),
                ));
            }
        }
    }

    // Cancellation fired: give in-flight connections their drain window
    // within one shared deadline, then abort stragglers so serve never
    // outlives the supervisor's view of the listener.
    let started = std::time::Instant::now();
    for mut task in connections {
        let remaining = SHUTDOWN_DRAIN.saturating_sub(started.elapsed());
        if tokio::time::timeout(remaining, &mut task).await.is_err() {
            task.abort();
        }
    }

    Ok(())
}

/// One request through the per-connection service: tower 0.5's `call` takes
/// `&mut self`, hence the owned, mutable parameter (same shape the gateway's
/// `serve_while_current` uses).
async fn call_webapp_service<S>(
    mut svc: S,
    req: hyper::Request<hyper::body::Incoming>,
) -> std::result::Result<axum::response::Response, std::convert::Infallible>
where
    S: tower::Service<
            hyper::Request<hyper::body::Incoming>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
{
    tower::Service::call(&mut svc, req).await
}

/// Serve one connection until it closes, or gracefully on cancellation.
/// Returns the task handle so `serve` can wait out the drain window.
fn spawn_connection<S>(
    svc: S,
    tcp_stream: tokio::net::TcpStream,
    cancel: CancellationToken,
    peer_guard: PeerGuard,
) -> tokio::task::JoinHandle<()>
where
    S: tower::Service<
            hyper::Request<hyper::body::Incoming>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        > + Clone
        + Send
        + 'static,
    S::Future: Send,
{
    zeroclaw_spawn::spawn!(async move {
        let _peer_guard = peer_guard;
        let hyper_svc = hyper::service::service_fn(move |req| {
            let svc = svc.clone();
            async move { call_webapp_service(svc, req).await }
        });
        let mut builder =
            hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
        {
            let mut http1 = builder.http1();
            http1.timer(hyper_util::rt::TokioTimer::new());
            http1.header_read_timeout(Some(HEADER_READ_TIMEOUT));
        }
        let connection =
            builder.serve_connection(hyper_util::rt::TokioIo::new(tcp_stream), hyper_svc);
        tokio::pin!(connection);
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                connection.as_mut().graceful_shutdown();
                let _ = tokio::time::timeout(SHUTDOWN_DRAIN, connection).await;
            }
            served = &mut connection => {
                if let Err(err) = served {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(::serde_json::json!({"error": format!("{err}")})),
                        "webapp: connection error"
                    );
                }
            }
        }
    })
}

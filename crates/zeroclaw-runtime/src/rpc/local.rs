//! Local IPC transport for the RPC layer.

use super::context::RpcContext;
use super::dispatch::{LocalRpcSessionChannelFactory, RpcAccessPolicy, RpcDispatcher};
use super::transport::RpcTransport;
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
#[cfg(all(test, unix))]
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zeroclaw_config::schema::Config;

use platform::LocalStream;

pub(crate) use zeroclaw_rpc_proto::MAX_FRAME_BYTES;

/// Best-effort deadline for half-closing a local stream after daemon
/// cancellation. Windows named-pipe shutdown can wait on a non-reading peer.
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Deadline for writing one frame to a local peer. A peer that stops reading
/// for this long is disconnected, the same bound the WSS plane applies with
/// its `PEER_WRITE_TIMEOUT`, so one stalled client cannot park the producers
/// that feed its queue indefinitely.
pub(crate) const LOCAL_PEER_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for a new connection to complete `initialize`, counted from
/// accept. A client that connects and never initializes would otherwise hold
/// one of the `rpc.max_local_connections` slots for as long as it stays open.
const LOCAL_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for receiving one frame, counted from its first byte. The wait
/// between frames is not bounded, so an initialized client may sit idle; a
/// frame that is started and never finished is, however slowly its bytes
/// arrive.
const LOCAL_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the reader waits for a terminal error frame to reach the peer
/// before it closes the connection anyway.
pub(crate) const TERMINAL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for telling a refused client why it was refused.
const REFUSAL_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// Refusal notices in flight at once. Past this, further refused clients are
/// closed without the notice, so a flood cannot grow unbounded work.
const MAX_PENDING_REFUSALS: usize = 16;

/// Limits the local listener applies to every connection it accepts.
#[derive(Debug, Clone, Copy)]
pub struct LocalListenerLimits {
    /// Ceiling on concurrently open connections (`rpc.max_local_connections`).
    pub max_connections: usize,
    /// Deadline for writing one frame to a peer.
    pub write_timeout: Duration,
    /// Deadline for a new connection to complete `initialize`.
    pub initialize_timeout: Duration,
    /// Deadline for receiving one frame once its first byte has arrived.
    pub frame_read_timeout: Duration,
}

impl LocalListenerLimits {
    pub fn from_config(config: &Config) -> Self {
        Self {
            // `Semaphore::new` panics above `MAX_PERMITS`, so an absurd
            // configured value is clamped rather than taking the listener down.
            max_connections: config
                .rpc
                .max_local_connections
                .clamp(1, tokio::sync::Semaphore::MAX_PERMITS),
            write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
            initialize_timeout: LOCAL_INITIALIZE_TIMEOUT,
            frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
        }
    }
}

/// A last frame for the peer, written ahead of the ordinary queue. The writer
/// stops after it, so the peer reads the frame and then end of stream.
pub(crate) struct TerminalFrame {
    pub(crate) line: String,
    pub(crate) written: tokio::sync::oneshot::Sender<()>,
}

/// Serialize a JSON-RPC error response with a null id, for failures that are
/// not attributable to a request the peer sent.
fn unattributed_error_line(code: i32, message: String, data: serde_json::Value) -> String {
    let response = zeroclaw_api::jsonrpc::JsonRpcResponse {
        jsonrpc: zeroclaw_api::jsonrpc::JSONRPC_VERSION,
        result: None,
        error: Some(zeroclaw_api::jsonrpc::JsonRpcError {
            code,
            message,
            data: Some(data),
        }),
        id: serde_json::Value::Null,
    };
    // Serializing a response built from strings and JSON values cannot fail;
    // an empty line would only mean the peer sees end of stream without it.
    let mut line = serde_json::to_string(&response).unwrap_or_default();
    line.push('\n');
    line
}

pub(crate) fn frame_too_large_line() -> String {
    unattributed_error_line(
        zeroclaw_api::jsonrpc::error_codes::INVALID_REQUEST,
        format!("Frame exceeds the {MAX_FRAME_BYTES}-byte local RPC frame limit"),
        serde_json::json!({ "reason": "frame_too_large", "limit_bytes": MAX_FRAME_BYTES }),
    )
}

fn frame_timeout_line(timeout: Duration) -> String {
    unattributed_error_line(
        zeroclaw_api::jsonrpc::error_codes::INVALID_REQUEST,
        format!(
            "Frame was not completed within {} ms of its first byte",
            timeout.as_millis()
        ),
        serde_json::json!({ "reason": "frame_timeout", "limit_ms": timeout.as_millis() as u64 }),
    )
}

fn connection_limit_line(limit: usize) -> String {
    unattributed_error_line(
        zeroclaw_api::jsonrpc::error_codes::CONNECTION_LIMIT_REACHED,
        format!(
            "The daemon already has {limit} local RPC connections open; close idle \
             clients or raise rpc.max_local_connections"
        ),
        serde_json::json!({ "reason": "connection_limit", "limit": limit }),
    )
}

/// Backoff after a transient `accept()` error so the serve loop does not
/// hot-spin while the condition (e.g. fd exhaustion) clears.
const ACCEPT_ERROR_BACKOFF_MS: u64 = 50;

/// File-descriptor exhaustion errno values, stable across the Unix targets
/// we support (Linux, macOS, BSD).
#[cfg(unix)]
const EMFILE: i32 = 24; // too many open files (this process)
#[cfg(unix)]
const ENFILE: i32 = 23; // too many open files (system-wide)

fn is_recoverable_accept_error(e: &std::io::Error) -> bool {
    if matches!(
        e.kind(),
        ErrorKind::ConnectionAborted | ErrorKind::Interrupted | ErrorKind::WouldBlock
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(e.raw_os_error(), Some(EMFILE) | Some(ENFILE)) {
        return true;
    }
    false
}

pub fn socket_path(config: &Config) -> PathBuf {
    if let Ok(p) = std::env::var("ZEROCLAW_SOCKET") {
        return PathBuf::from(p);
    }
    platform::default_endpoint(&config.data_dir)
}

#[derive(Debug, thiserror::Error)]
pub enum LocalRpcCallError {
    #[error("local daemon is unavailable at {path}: {source}")]
    Unavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local daemon protocol failed: {0}")]
    Protocol(String),
    #[error("local daemon rejected the request ({code}): {message}")]
    Remote { code: i64, message: String },
}

#[cfg(unix)]
async fn connect_client(path: &std::path::Path) -> std::io::Result<tokio::net::UnixStream> {
    platform::require_addressable_path(path)?;
    tokio::net::UnixStream::connect(path).await
}

/// Open the client end of the named pipe at `path`, waiting out a server
/// that is between instances. A pipe nobody serves fails with `NotFound`.
#[cfg(windows)]
pub async fn connect_client(
    path: &std::path::Path,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let name = path.to_string_lossy();
    for _ in 0..50 {
        match ClientOptions::new().open(name.as_ref()) {
            Ok(client) => return Ok(client),
            Err(error) if error.raw_os_error() == Some(231) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::TimedOut,
        format!("named pipe {name} remained busy"),
    ))
}

async fn request_response<S>(
    stream: &mut BufReader<S>,
    id: &str,
    method: &str,
    params: serde_json::Value,
) -> std::result::Result<serde_json::Value, LocalRpcCallError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&request)
        .map_err(|error| LocalRpcCallError::Protocol(error.to_string()))?;
    encoded.push(b'\n');
    stream
        .get_mut()
        .write_all(&encoded)
        .await
        .map_err(|error| LocalRpcCallError::Protocol(error.to_string()))?;

    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read_line(&mut line))
            .await
            .map_err(|_| LocalRpcCallError::Protocol(format!("{method} response timed out")))?
            .map_err(|error| LocalRpcCallError::Protocol(error.to_string()))?;
        if read == 0 {
            return Err(LocalRpcCallError::Protocol(format!(
                "daemon closed the connection during {method}"
            )));
        }
        let frame: serde_json::Value = serde_json::from_str(line.trim())
            .map_err(|error| LocalRpcCallError::Protocol(error.to_string()))?;
        if frame.get("id") != Some(&serde_json::Value::String(id.to_string())) {
            continue;
        }
        if let Some(error) = frame.get("error") {
            return Err(LocalRpcCallError::Remote {
                code: error
                    .get("code")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(-1),
                message: error
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown RPC error")
                    .to_string(),
            });
        }
        return frame.get("result").cloned().ok_or_else(|| {
            LocalRpcCallError::Protocol(format!("{method} response omitted result"))
        });
    }
}

/// Call one administrative method on the daemon owning `config`.
pub async fn call_local(
    config: &Config,
    method: &str,
    params: serde_json::Value,
) -> std::result::Result<serde_json::Value, LocalRpcCallError> {
    let path = socket_path(config);
    let stream = connect_client(&path)
        .await
        .map_err(|source| LocalRpcCallError::Unavailable {
            path: path.clone(),
            source,
        })?;
    let mut stream = BufReader::new(stream);
    let initialize = request_response(
        &mut stream,
        "cli-initialize",
        "initialize",
        serde_json::json!({
            "protocol_version": super::dispatch::RPC_PROTOCOL_VERSION,
            "clientCapabilities": {},
        }),
    )
    .await?;
    let server_version = initialize
        .get("server_version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            LocalRpcCallError::Protocol("initialize response omitted server_version".to_string())
        })?;
    if server_version != env!("CARGO_PKG_VERSION") {
        return Err(LocalRpcCallError::Protocol(format!(
            "daemon version {server_version} does not match CLI {}",
            env!("CARGO_PKG_VERSION")
        )));
    }
    request_response(&mut stream, "cli-request", method, params).await
}

// ── Transport ────────────────────────────────────────────────────

/// Platform-neutral half-read type produced by `tokio::io::split`.
type LocalReadHalf = tokio::io::ReadHalf<LocalStream>;

pub struct LocalTransport {
    reader: BufReader<LocalReadHalf>,
    writer_tx: mpsc::Sender<String>,
    terminal_tx: mpsc::Sender<TerminalFrame>,
    peer_label: String,
    /// Kernel-reported peer uid (Unix). `None` on Windows named pipes or
    /// when the kernel query fails — absence of a credential, never a
    /// credential of its own.
    peer_uid: Option<u32>,
    /// Deadline for one frame, counted from its first byte.
    frame_read_timeout: Duration,
}

/// Timing bounds for one connection's writer task.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WriterTimeouts {
    /// Deadline for one frame; past it the connection is cancelled.
    pub(crate) write: Duration,
    /// Deadline for the final half-close.
    pub(crate) shutdown: Duration,
}

enum WriteOutcome {
    Written,
    Stopped,
}

/// Write one frame under the per-frame deadline. A peer that does not drain
/// the frame in time, or whose stream fails the write, is disconnected by
/// cancelling the connection token, which also ends the dispatcher reading
/// from it. The dispatcher ignores failed sends, so without the cancel a
/// peer that can still send would keep a connection whose answers are lost.
async fn write_frame<W>(
    writer: &mut W,
    line: &str,
    cancel: &CancellationToken,
    write_timeout: Duration,
    peer_label: &str,
) -> WriteOutcome
where
    W: AsyncWrite + Unpin,
{
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return WriteOutcome::Stopped,
        result = tokio::time::timeout(write_timeout, writer.write_all(line.as_bytes())) => result,
    };
    match result {
        Ok(Ok(())) => WriteOutcome::Written,
        Ok(Err(error)) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "peer": peer_label,
                        "error_kind": format!("{:?}", error.kind()),
                    })),
                "local RPC write failed; closing its connection"
            );
            cancel.cancel();
            WriteOutcome::Stopped
        }
        Err(_) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "peer": peer_label,
                        "write_timeout_secs": write_timeout.as_secs(),
                    })),
                "local RPC peer stopped reading; closing its connection"
            );
            cancel.cancel();
            WriteOutcome::Stopped
        }
    }
}

pub(crate) async fn run_writer<W>(
    mut writer: W,
    mut writer_rx: mpsc::Receiver<String>,
    mut terminal_rx: mpsc::Receiver<TerminalFrame>,
    cancel: CancellationToken,
    timeouts: WriterTimeouts,
    peer_label: String,
) where
    W: AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            Some(terminal) = terminal_rx.recv() => {
                let outcome =
                    write_frame(&mut writer, &terminal.line, &cancel, timeouts.write, &peer_label)
                        .await;
                if matches!(outcome, WriteOutcome::Written) {
                    let _ = terminal.written.send(());
                }
                break;
            }
            line = writer_rx.recv() => {
                let Some(mut line) = line else { break };
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                let outcome =
                    write_frame(&mut writer, &line, &cancel, timeouts.write, &peer_label).await;
                if matches!(outcome, WriteOutcome::Stopped) {
                    break;
                }
            }
        }
    }
    // Release any producer parked on a full queue before the bounded
    // half-close, as the WSS writer does.
    drop(writer_rx);
    drop(terminal_rx);
    let _ = tokio::time::timeout(timeouts.shutdown, writer.shutdown()).await;
}

impl LocalTransport {
    pub fn new(
        stream: LocalStream,
        cancel: CancellationToken,
        write_timeout: Duration,
        frame_read_timeout: Duration,
    ) -> Self {
        let peer_label = platform::peer_label_from(&stream);
        let peer_uid = platform::peer_uid_from(&stream);
        let (read_half, write_half) = tokio::io::split(stream);

        let (writer_tx, writer_rx) = mpsc::channel::<String>(64);
        let (terminal_tx, terminal_rx) = mpsc::channel::<TerminalFrame>(1);
        // Session approval channels and log forwarders retain writer senders
        // past disconnect, so channel closure alone cannot end this task.
        // Cancellation interrupts both queue waits and an in-flight write;
        // each write and the final shutdown are bounded for suspended peers,
        // and a stalled or failed write cancels the connection.
        let writer_peer_label = peer_label.clone();
        zeroclaw_spawn::spawn!(run_writer(
            write_half,
            writer_rx,
            terminal_rx,
            cancel,
            WriterTimeouts {
                write: write_timeout,
                shutdown: SHUTDOWN_TIMEOUT,
            },
            writer_peer_label,
        ));

        Self {
            reader: BufReader::new(read_half),
            writer_tx,
            terminal_tx,
            peer_label,
            peer_uid,
            frame_read_timeout,
        }
    }

    /// Tell the peer why its connection is closing, then let the caller end
    /// it. The frame bypasses the ordinary queue, which may be full, and the
    /// writer stops once it is written, so the peer sees the error followed
    /// by end of stream. Bounded: a peer that will not read it is closed
    /// anyway once [`TERMINAL_FRAME_TIMEOUT`] passes.
    async fn send_terminal(&self, line: String) {
        let (written, written_rx) = tokio::sync::oneshot::channel();
        let delivered = tokio::time::timeout(TERMINAL_FRAME_TIMEOUT, async {
            if self
                .terminal_tx
                .send(TerminalFrame { line, written })
                .await
                .is_err()
            {
                return;
            }
            let _ = written_rx.await;
        })
        .await;
        if delivered.is_err() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"peer": self.peer_label})),
                "local RPC peer did not accept the closing error frame in time"
            );
        }
    }
}

#[async_trait]
impl RpcTransport for LocalTransport {
    fn writer(&self) -> mpsc::Sender<String> {
        self.writer_tx.clone()
    }

    async fn next_frame(&mut self) -> Option<String> {
        // The wait for a frame to start is not bounded here: an initialized
        // client may stay idle, and the dispatcher bounds the wait for
        // `initialize` itself.
        match self.reader.fill_buf().await {
            Ok(available) if !available.is_empty() => {}
            _ => return None,
        }
        // A frame has started, and it must finish within the read deadline
        // counted from this first byte, so a peer that dribbles bytes cannot
        // hold its connection, and a frame's worth of buffer, indefinitely.
        let deadline = tokio::time::Instant::now() + self.frame_read_timeout;
        let mut buf: Vec<u8> = Vec::new();
        let mut limited = (&mut self.reader).take(MAX_FRAME_BYTES + 1);
        let Ok(read) = tokio::time::timeout_at(deadline, limited.read_until(b'\n', &mut buf)).await
        else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "peer": self.peer_label,
                        "frame_read_timeout_ms": self.frame_read_timeout.as_millis() as u64,
                        "received_bytes": buf.len(),
                    })),
                "local RPC peer did not finish a frame in time; closing the connection"
            );
            self.send_terminal(frame_timeout_line(self.frame_read_timeout))
                .await;
            return None;
        };
        match read {
            Ok(0) => None,
            Ok(_) => {
                if buf.len() as u64 > MAX_FRAME_BYTES {
                    // The rest of the oversized frame is still unread, so
                    // there is no next frame boundary to resynchronize on:
                    // report the limit and close.
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "peer": self.peer_label,
                                "limit_bytes": MAX_FRAME_BYTES,
                            })),
                        "local RPC frame exceeded the size limit; closing the connection"
                    );
                    self.send_terminal(frame_too_large_line()).await;
                    return None;
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
            Err(_) => None,
        }
    }

    fn peer_label(&self) -> String {
        self.peer_label.clone()
    }

    fn kind(&self) -> super::transport::TransportKind {
        super::transport::TransportKind::Local
    }

    fn credential(&self) -> crate::security::auth_provider::Credential {
        match self.peer_uid {
            Some(uid) => crate::security::auth_provider::Credential::Peercred { uid },
            None => crate::security::auth_provider::Credential::None,
        }
    }
}

/// Run the local IPC RPC listener as a daemon subsystem.
/// `client_count` is incremented on connect, decremented on disconnect.
/// The daemon uses it for `--ephemeral` shutdown logic.
///
/// Limits come from `[rpc]` in the configuration current at listener start.
pub async fn run_local_listener(
    ctx: Arc<RpcContext>,
    cancel: CancellationToken,
    client_count: Arc<AtomicUsize>,
    readiness: Option<crate::daemon::SocketReadinessReporter>,
) -> Result<()> {
    run_local_listener_with_factory(ctx, cancel, client_count, readiness, None).await
}

pub async fn run_local_listener_with_factory(
    ctx: Arc<RpcContext>,
    cancel: CancellationToken,
    client_count: Arc<AtomicUsize>,
    readiness: Option<crate::daemon::SocketReadinessReporter>,
    channel_factory: Option<LocalRpcSessionChannelFactory>,
) -> Result<()> {
    let limits = LocalListenerLimits::from_config(&ctx.config.read());
    run_local_listener_with_factory_and_limits(
        ctx,
        cancel,
        client_count,
        readiness,
        channel_factory,
        limits,
    )
    .await
}

/// [`run_local_listener`] with explicit limits.
pub async fn run_local_listener_with_limits(
    ctx: Arc<RpcContext>,
    cancel: CancellationToken,
    client_count: Arc<AtomicUsize>,
    readiness: Option<crate::daemon::SocketReadinessReporter>,
    limits: LocalListenerLimits,
) -> Result<()> {
    run_local_listener_with_factory_and_limits(ctx, cancel, client_count, readiness, None, limits)
        .await
}

async fn run_local_listener_with_factory_and_limits(
    ctx: Arc<RpcContext>,
    cancel: CancellationToken,
    client_count: Arc<AtomicUsize>,
    readiness: Option<crate::daemon::SocketReadinessReporter>,
    channel_factory: Option<LocalRpcSessionChannelFactory>,
    limits: LocalListenerLimits,
) -> Result<()> {
    let path = {
        let config = ctx.config.read();
        socket_path(&config)
    };
    let connection_permits = Arc::new(tokio::sync::Semaphore::new(limits.max_connections));
    let refusal_permits = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_REFUSALS));
    // Set while connections are being refused, so a flood logs once when the
    // ceiling is reached rather than once per refused connection.
    let mut refusing = false;

    platform::prepare_parent(&path).await?;
    let (mut listener, _endpoint_guard) = platform::bind(&path)
        .await
        .context("binding local IPC endpoint")?;

    platform::secure_endpoint(&path).await;

    if let Some(readiness) = readiness {
        readiness.report_ready();
    }

    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_attrs(::serde_json::json!({"path": path.display().to_string()})),
        "RPC local IPC listening"
    );

    let connections_cancel = cancel.child_token();
    let mut connection_tasks = tokio::task::JoinSet::new();
    let mut listener_result: Result<()> = Ok(());
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "RPC local IPC shutting down"
                );
                break;
            }
            completed = connection_tasks.join_next(), if !connection_tasks.is_empty() => {
                if let Some(Err(error)) = completed {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!("RPC local IPC connection task failed: {error}")
                    );
                }
            }
            accept = platform::accept(&mut listener, &path) => {
                let stream = match accept {
                    Ok(v) => v,
                    Err(e) => {
                        if e.downcast_ref::<std::io::Error>().is_some_and(is_recoverable_accept_error) {
                            // Transient (e.g. EMFILE under fd pressure):
                            // the listener is still valid. Back off briefly
                            // to avoid hot-spinning, then keep serving
                            // rather than killing the daemon
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                                &format!("local IPC accept() transient error: {e}")
                            );
                            tokio::time::sleep(Duration::from_millis(ACCEPT_ERROR_BACKOFF_MS)).await;
                            continue;
                        }
                        listener_result = Err(e).context("local IPC accept error");
                        break;
                    }
                };

                let Ok(permit) = connection_permits.clone().try_acquire_owned() else {
                    // Over the ceiling: tell the client why and close. The
                    // notice is written off the accept loop under a short
                    // deadline and a cap on concurrent notices, so a flood
                    // cannot stall accepting; a client that is refused is not
                    // counted as connected for `--ephemeral` shutdown.
                    if let Ok(notice_permit) = refusal_permits.clone().try_acquire_owned() {
                        let notice = connection_limit_line(limits.max_connections);
                        zeroclaw_spawn::spawn!(async move {
                            let _notice_permit = notice_permit;
                            let mut stream = stream;
                            let _ = tokio::time::timeout(
                                REFUSAL_WRITE_TIMEOUT,
                                stream.write_all(notice.as_bytes()),
                            )
                            .await;
                            let _ =
                                tokio::time::timeout(REFUSAL_WRITE_TIMEOUT, stream.shutdown()).await;
                        });
                    }
                    if !refusing {
                        refusing = true;
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                .with_attrs(::serde_json::json!({
                                    "limit": limits.max_connections,
                                    "setting": "rpc.max_local_connections",
                                })),
                            "local RPC connection ceiling reached; refusing new connections \
                             until one closes"
                        );
                    }
                    continue;
                };
                refusing = false;

                let ctx = ctx.clone();
                let conn_cancel = connections_cancel.child_token();
                let channel_factory = channel_factory.clone();

                // Counted here rather than inside the task so an accepted
                // connection is visible to the daemon immediately.
                let activity = crate::rpc::ConnectionActivity::new(client_count.clone());
                let write_timeout = limits.write_timeout;
                let frame_read_timeout = limits.frame_read_timeout;
                let initialize_deadline = tokio::time::Instant::now() + limits.initialize_timeout;

                connection_tasks.spawn(async move {
                    let _permit = permit;
                    let _count_guard = activity.clone();
                    let mut transport =
                        LocalTransport::new(stream, conn_cancel.clone(), write_timeout, frame_read_timeout);
                    let peer = transport.peer_label();
                    let writer_tx = transport.writer();
                    let mut dispatcher = RpcDispatcher::new_with_cancel_and_channel_access(
                        ctx.clone(),
                        writer_tx,
                        peer,
                        conn_cancel.clone(),
                        RpcAccessPolicy::TrustedLocal,
                        channel_factory,
                    )
                    .with_connection_activity(activity)
                    .with_initialize_deadline(initialize_deadline)
                    // The transport's kind and kernel-supplied peer credential
                    // feed principal authentication at `initialize`.
                    .with_transport(transport.kind(), transport.credential());
                    tokio::select! {
                        _ = dispatcher.run(&mut transport) => {}
                        _ = conn_cancel.cancelled() => {}
                    }
                    // Keep this sequencing in the connection task instead of
                    // wrapping it in `RpcDispatcher::run_connection`: the
                    // dispatcher request future is large enough that the
                    // extra nested async frame can overflow Tokio's normal
                    // worker stack in ordinary local-listener tests.
                    dispatcher.shutdown().await;

                    // Epoch-checked for the same reason as the WSS teardown: a
                    // reconnect adopting this TUI id must not be evicted by the
                    // displaced connection's later cleanup.
                    if let Some((tui_id, tui_epoch)) = dispatcher.tui_registration() {
                        ctx.tui_registry.unregister(tui_id, tui_epoch);
                        use ::zeroclaw_log::Instrument as _;
                        let span = ::zeroclaw_log::info_span!(
                            target: "zeroclaw_log_internal_scope",
                            "zeroclaw_scope",
                            owner_tui_id = %tui_id,
                            channel = "rpc",
                        );
                        async {
                            ::zeroclaw_log::record!(
                                INFO,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                    .with_category(::zeroclaw_log::EventCategory::Agent),
                                "TUI disconnected; sessions retained (persistent)"
                            );
                        }
                        .instrument(span)
                        .await;
                    }
                });
            }
        }
    }

    connections_cancel.cancel();
    // Drain accepted connection tasks. Each connection cancels its prompts
    // and drains them in `dispatcher.shutdown().await`. In-flight prompts have
    // up to CANCEL_GRACE (5 seconds) to unwind cooperatively. If a connection
    // exceeds that window, force-abort remaining connection tasks and join them;
    // aborting a connection drops its dispatcher, which aborts the prompt
    // handles it still owns.
    tokio::select! {
        _ = async {
            while connection_tasks.join_next().await.is_some() {}
        } => {}
        _ = tokio::time::sleep(crate::rpc::CONNECTION_DRAIN_GRACE) => {
            connection_tasks.shutdown().await;
        }
    }

    listener_result
}

// ── Platform shims ───────────────────────────────────────────────

#[cfg(unix)]
mod platform {
    use anyhow::{Context, Result};
    use std::fs::{File, Metadata, OpenOptions, TryLockError};
    use std::io::ErrorKind;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use tokio::net::{UnixListener, UnixStream};

    pub type LocalListener = UnixListener;
    pub type LocalStream = UnixStream;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct SocketIdentity {
        device: u64,
        inode: u64,
    }

    impl SocketIdentity {
        fn from_metadata(metadata: &Metadata) -> Self {
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }

        fn read(path: &Path) -> std::io::Result<Self> {
            std::fs::symlink_metadata(path).map(|metadata| Self::from_metadata(&metadata))
        }
    }

    /// Serializes the complete Unix endpoint lifecycle across daemon processes.
    ///
    /// The sibling lock file is intentionally persistent: unlinking it would
    /// let two processes open different lock inodes and both believe they own
    /// cleanup authority. The kernel releases the advisory lock when this file
    /// handle is dropped or the process exits.
    ///
    /// Because `ZEROCLAW_SOCKET` may place the sibling in a shared directory,
    /// acquisition fails closed unless the directory entry and the opened
    /// inode provide stable, current-user ownership; see
    /// [`require_trusted_lock_dir`] and [`require_trusted_lock_file`].
    #[derive(Debug)]
    pub(super) struct EndpointLock {
        _file: File,
    }

    /// Rejects lock directories whose entries another local user could seed
    /// or replace.
    ///
    /// A directory is trustworthy when it is owned by the current user or
    /// root and is not group/other-writable — unless the sticky bit is set,
    /// which restricts unlink and rename to the entry owner and keeps
    /// `/tmp`-style shared socket directories usable.
    fn require_trusted_lock_dir(lock_path: &Path) -> Result<()> {
        let parent = match lock_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let metadata = std::fs::metadata(parent).with_context(|| {
            format!(
                "inspecting local IPC endpoint lock directory {}",
                parent.display()
            )
        })?;
        // SAFETY: `geteuid` is a parameter-free process query with no pointer
        // arguments or memory ownership requirements.
        let euid = unsafe { libc::geteuid() };
        let mode = metadata.mode();
        if metadata.uid() != euid && metadata.uid() != 0 {
            anyhow::bail!(
                "local IPC endpoint lock directory {} is owned by uid {}; \
                 it must belong to the daemon user or root",
                parent.display(),
                metadata.uid()
            );
        }
        if mode & 0o022 != 0 && mode & 0o1000 == 0 {
            anyhow::bail!(
                "local IPC endpoint lock directory {} is writable by other \
                 users without the sticky bit; its entries could be replaced. \
                 Restrict it (chmod go-w or +t) or point ZEROCLAW_SOCKET at a \
                 private directory",
                parent.display()
            );
        }
        Ok(())
    }

    /// Rejects pre-existing lock entries that do not provide the guarantees a
    /// freshly created lock would have.
    ///
    /// The inode must be a regular file owned by the current user with no
    /// group/other access, and still linked at the time of inspection. A
    /// foreign-owned or permissive entry could be locked by another local
    /// user to block startup, or unlinked and recreated by its owner to hand
    /// two daemons different lock inodes.
    fn require_trusted_lock_file(metadata: &Metadata, lock_path: &Path) -> Result<()> {
        if !metadata.file_type().is_file() {
            anyhow::bail!(
                "local IPC endpoint lock {} is not a regular file; remove it \
                 or choose a different socket path",
                lock_path.display()
            );
        }
        // SAFETY: `geteuid` is a parameter-free process query with no pointer
        // arguments or memory ownership requirements.
        let euid = unsafe { libc::geteuid() };
        if metadata.uid() != euid {
            anyhow::bail!(
                "local IPC endpoint lock {} is owned by uid {}, not the \
                 daemon user; remove it or choose a different socket path",
                lock_path.display(),
                metadata.uid()
            );
        }
        if metadata.mode() & 0o077 != 0 {
            anyhow::bail!(
                "local IPC endpoint lock {} is accessible to other users \
                 (mode {:o}); restrict it to 0600 or remove it",
                lock_path.display(),
                metadata.mode() & 0o7777
            );
        }
        if metadata.nlink() == 0 {
            anyhow::bail!(
                "local IPC endpoint lock {} was unlinked while being opened",
                lock_path.display()
            );
        }
        Ok(())
    }

    impl EndpointLock {
        pub(super) fn acquire(path: &Path) -> Result<Self> {
            let mut lock_name = path.as_os_str().to_os_string();
            lock_name.push(".lock");
            let lock_path = PathBuf::from(lock_name);
            require_trusted_lock_dir(&lock_path)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&lock_path)
                .with_context(|| {
                    format!(
                        "opening local IPC endpoint lifecycle lock {}",
                        lock_path.display()
                    )
                })?;
            let metadata = file.metadata().with_context(|| {
                format!(
                    "inspecting local IPC endpoint lifecycle lock {}",
                    lock_path.display()
                )
            })?;
            require_trusted_lock_file(&metadata, &lock_path)?;

            match file.try_lock() {
                Ok(()) => {
                    // The directory entry must still name the locked inode.
                    // A swap between open and lock would let a second daemon
                    // lock the replacement and re-enter the split-ownership
                    // race this lock exists to prevent.
                    let current = SocketIdentity::read(&lock_path).with_context(|| {
                        format!(
                            "confirming local IPC endpoint lifecycle lock {}",
                            lock_path.display()
                        )
                    })?;
                    if current != SocketIdentity::from_metadata(&metadata) {
                        anyhow::bail!(
                            "local IPC endpoint lock {} was replaced while being \
                             acquired; refusing to share lifecycle ownership",
                            lock_path.display()
                        );
                    }
                    Ok(Self { _file: file })
                }
                Err(TryLockError::WouldBlock) => Err(std::io::Error::new(
                    ErrorKind::AddrInUse,
                    format!(
                        "local IPC endpoint lifecycle is already owned at {}",
                        path.display()
                    ),
                )
                .into()),
                Err(TryLockError::Error(error)) => Err(error).with_context(|| {
                    format!(
                        "locking local IPC endpoint lifecycle at {}",
                        lock_path.display()
                    )
                }),
            }
        }
    }

    /// Removes the bound socket only while the path still names this listener.
    ///
    /// A path can be unlinked and rebound while the original listener remains
    /// alive. Comparing device and inode prevents the old listener from
    /// deleting the replacement endpoint when it shuts down.
    pub struct EndpointGuard {
        path: PathBuf,
        identity: SocketIdentity,
        _lock: EndpointLock,
    }

    impl Drop for EndpointGuard {
        fn drop(&mut self) {
            if SocketIdentity::read(&self.path).ok() == Some(self.identity) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    pub fn default_endpoint(data_dir: &Path) -> PathBuf {
        data_dir.join("daemon.sock")
    }

    /// Creates the endpoint directory and tightens it to owner-only access.
    ///
    /// The chmod is best-effort on purpose: a directory this process just
    /// created is already chmoddable, while a pre-existing shared directory
    /// (e.g. `/tmp` for an external `ZEROCLAW_SOCKET`) rejects it and is
    /// instead vetted by [`require_trusted_lock_dir`] before the lifecycle
    /// lock is acquired. That check — not this chmod — is what decides
    /// whether the directory is safe to hold the lock.
    pub async fn prepare_parent(path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .await
                .ok();
        }
        Ok(())
    }

    pub async fn remove_stale(path: &Path) -> Result<()> {
        let observed = match tokio::fs::symlink_metadata(path).await {
            Ok(metadata) => SocketIdentity::from_metadata(&metadata),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("inspecting local IPC endpoint"),
        };

        match UnixStream::connect(path).await {
            Ok(_) => Err(std::io::Error::new(
                ErrorKind::AddrInUse,
                format!(
                    "local IPC endpoint is already serving at {}",
                    path.display()
                ),
            )
            .into()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) if error.kind() != ErrorKind::ConnectionRefused => {
                Err(error).context("probing existing local IPC endpoint")
            }
            Err(_) => {
                let current = match tokio::fs::symlink_metadata(path).await {
                    Ok(metadata) => SocketIdentity::from_metadata(&metadata),
                    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
                    Err(error) => {
                        return Err(error).context("rechecking stale local IPC endpoint");
                    }
                };

                if current != observed {
                    return Err(std::io::Error::new(
                        ErrorKind::AddrInUse,
                        format!(
                            "local IPC endpoint changed while being probed at {}",
                            path.display()
                        ),
                    )
                    .into());
                }

                tokio::fs::remove_file(path)
                    .await
                    .context("removing stale socket")
            }
        }
    }

    pub(super) async fn bind_locked(
        path: &Path,
        lock: EndpointLock,
    ) -> Result<(LocalListener, EndpointGuard)> {
        remove_stale(path).await?;
        let listener = UnixListener::bind(path).context("binding unix socket")?;
        let identity = SocketIdentity::read(path).context("identifying bound unix socket")?;
        Ok((
            listener,
            EndpointGuard {
                path: path.to_path_buf(),
                identity,
                _lock: lock,
            },
        ))
    }

    /// Longest socket path `bind(2)` accepts on this platform, in bytes.
    ///
    /// `sun_path` is the trailing field of `sockaddr_un` (104 bytes on macOS
    /// and the BSDs, 108 on Linux) and one byte is reserved for the
    /// terminating NUL, matching the check `std` performs before the syscall.
    pub(super) const MAX_SOCKET_PATH_BYTES: usize = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path)
        - 1;

    /// Rejects a path `bind(2)` cannot address before any lifecycle state exists.
    ///
    /// `std` reports the same condition as a bare `InvalidInput` that names
    /// neither the path nor the limit, and by then the sibling lock file
    /// would already have been created for an endpoint that can never exist.
    pub(super) fn require_bindable_path(path: &Path) -> Result<()> {
        require_addressable_path(path)?;
        Ok(())
    }

    /// Same check as [`require_bindable_path`] for the client side, so a
    /// connect to an over-long path fails with the remedy instead of std's
    /// bare `InvalidInput`.
    pub(super) fn require_addressable_path(path: &Path) -> std::io::Result<()> {
        use std::os::unix::ffi::OsStrExt;

        let len = path.as_os_str().as_bytes().len();
        if len > MAX_SOCKET_PATH_BYTES {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "local IPC socket path {} is {len} bytes but this platform allows at most \
                     {MAX_SOCKET_PATH_BYTES}; set ZEROCLAW_SOCKET to a shorter path or use a \
                     shorter --config-dir",
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    pub async fn bind(path: &Path) -> Result<(LocalListener, EndpointGuard)> {
        require_bindable_path(path)?;
        let lock = EndpointLock::acquire(path)?;
        bind_locked(path, lock).await
    }

    pub async fn secure_endpoint(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .await
            .ok();
    }

    pub async fn accept(listener: &mut LocalListener, _path: &Path) -> Result<LocalStream> {
        let (stream, _addr) = listener
            .accept()
            .await
            .context("accepting local connection")?;
        Ok(stream)
    }

    pub fn peer_label_from(stream: &LocalStream) -> String {
        if let Ok(cred) = stream.peer_cred() {
            return format!("unix:pid={},uid={}", cred.pid().unwrap_or(0), cred.uid());
        }
        "unix:unknown".to_string()
    }

    /// Kernel-reported peer uid (`SO_PEERCRED` on Linux, `getpeereid`-
    /// equivalent on macOS/BSD via tokio's `peer_cred`). `None` when the
    /// query fails — the caller treats that as no credential.
    pub fn peer_uid_from(stream: &LocalStream) -> Option<u32> {
        stream.peer_cred().ok().map(|cred| cred.uid())
    }
}

#[cfg(windows)]
mod platform {
    use anyhow::{Context, Result};
    use std::path::{Path, PathBuf};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    /// On Windows the "listener" is a single pending server instance. After
    /// each accept the caller creates a new pending instance for the next
    /// client; see `accept`.
    pub type LocalListener = NamedPipeServer;
    pub type LocalStream = NamedPipeServer;
    pub struct EndpointGuard;

    pub fn default_endpoint(data_dir: &Path) -> PathBuf {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        data_dir.hash(&mut hasher);
        PathBuf::from(format!(r"\\.\pipe\zeroclaw-{:x}", hasher.finish()))
    }

    pub async fn prepare_parent(_path: &Path) -> Result<()> {
        // Named pipes live in the kernel object namespace, not the
        // filesystem — no parent directory to create.
        Ok(())
    }

    pub async fn bind(path: &Path) -> Result<(LocalListener, EndpointGuard)> {
        let name = path_to_pipe_name(path);
        let listener = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .with_context(|| format!("creating named pipe {name}"))?;
        Ok((listener, EndpointGuard))
    }

    pub async fn secure_endpoint(_path: &Path) {
        // The default ServerOptions ACL grants access to the creating user
        // and SYSTEM, matching the spirit of Unix 0o600. Stricter SDDL is
        // a separate hardening pass.
    }

    pub async fn accept(listener: &mut LocalListener, path: &Path) -> Result<LocalStream> {
        listener
            .connect()
            .await
            .context("awaiting named-pipe client")?;
        // Take the now-connected pipe and replace `listener` with a fresh
        // pending instance so the next accept call can wait on it.
        let next = ServerOptions::new()
            .create(path_to_pipe_name(path))
            .context("creating next named-pipe instance")?;
        let connected = std::mem::replace(listener, next);
        Ok(connected)
    }

    pub fn peer_label_from(_stream: &LocalStream) -> String {
        "pipe:local".to_string()
    }

    /// Named pipes carry no portable peer uid; the connection presents no
    /// transport-intrinsic credential and authenticates explicitly (or
    /// through the no-roster local compatibility path).
    pub fn peer_uid_from(_stream: &LocalStream) -> Option<u32> {
        None
    }

    fn path_to_pipe_name(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::dispatch::Method;
    #[cfg(unix)]
    use crate::rpc::dispatch::connection_test_support::AckFailureCase;
    use crate::rpc::session::SessionStore;
    use crate::rpc::types::InitializeParams;
    #[cfg(unix)]
    use crate::rpc::types::StatusResult;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use zeroclaw_api::jsonrpc::{JSONRPC_VERSION, JsonRpcRequest};
    use zeroclaw_infra::session_queue::SessionActorQueue;

    fn test_ctx(tmp: &std::path::Path) -> Arc<RpcContext> {
        let config = Config {
            data_dir: tmp.to_path_buf(),
            config_path: tmp.join("config.toml"),
            ..Config::default()
        };
        let session_queue = Arc::new(SessionActorQueue::new(4, 10, 60));
        let sessions = Arc::new(SessionStore::new(64, session_queue));
        RpcContext::minimal(config, sessions)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_failed_predecessor_notice_before_successor_local_ipc() {
        exercise_failed_predecessor_local_ipc(None, None, None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_ack_failure_delivery_releases_goal_command_local_ipc() {
        exercise_failed_predecessor_local_ipc(None, Some(AckFailureCase::Delivery), None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_ack_failure_delete_retries_after_notice_local_ipc() {
        exercise_failed_predecessor_local_ipc(None, Some(AckFailureCase::DeleteAfterNotice), None)
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_parked_predecessor_original_before_successor_local_ipc() {
        exercise_failed_predecessor_local_ipc(
            Some(crate::rpc::dispatch::connection_test_support::ParkedPredecessorCase::TailQueued),
            None,
            None,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_parked_predecessor_original_before_free_queue_successor_local_ipc() {
        exercise_failed_predecessor_local_ipc(
            Some(crate::rpc::dispatch::connection_test_support::ParkedPredecessorCase::FreeQueue),
            None,
            None,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_unseen_terminal_retries_owed_notice_local_ipc() {
        if crate::rpc::dispatch::connection_test_support::terminal_fixture_delegated_to_fresh_process(
            "rpc::local::tests::goal_unseen_terminal_retries_owed_notice_local_ipc",
        ).await { return; }
        exercise_failed_predecessor_local_ipc(
            None,
            None,
            Some(
                crate::rpc::dispatch::connection_test_support::TerminalAcknowledgementCase::Unseen,
            ),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_unseen_terminal_request_control_local_ipc() {
        if crate::rpc::dispatch::connection_test_support::terminal_fixture_delegated_to_fresh_process(
            "rpc::local::tests::goal_unseen_terminal_request_control_local_ipc",
        ).await { return; }
        exercise_failed_predecessor_local_ipc(
            None,
            None,
            Some(
                crate::rpc::dispatch::connection_test_support::TerminalAcknowledgementCase::Request,
            ),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_unseen_terminal_pending_tail_control_local_ipc() {
        if crate::rpc::dispatch::connection_test_support::terminal_fixture_delegated_to_fresh_process(
            "rpc::local::tests::goal_unseen_terminal_pending_tail_control_local_ipc",
        ).await { return; }
        exercise_failed_predecessor_local_ipc(None, None, Some(
            crate::rpc::dispatch::connection_test_support::TerminalAcknowledgementCase::PendingTail,
        )).await;
    }

    #[cfg(unix)]
    async fn exercise_failed_predecessor_local_ipc(
        parked: Option<crate::rpc::dispatch::connection_test_support::ParkedPredecessorCase>,
        ack_failure: Option<AckFailureCase>,
        terminal: Option<
            crate::rpc::dispatch::connection_test_support::TerminalAcknowledgementCase,
        >,
    ) {
        use crate::rpc::dispatch::connection_test_support::{
            exercise_failed_predecessor_transport, gate_failed_predecessor_publication,
            prepare_failed_predecessor_fixture, prepare_provider_error_predecessor_fixture,
        };
        const SID: &str = "failed-predecessor-local";
        const OWNER: &str = "failed-predecessor-owner";
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(tmp.path());
        let (registry, parent, ordinary, successor) = if parked.is_some() || terminal.is_some() {
            prepare_failed_predecessor_fixture(&mut ctx, tmp.path(), SID, OWNER).await
        } else {
            prepare_provider_error_predecessor_fixture(&mut ctx, tmp.path(), SID, OWNER).await
        };
        let gate = if parked.is_some() || terminal.is_some() {
            Some(
                gate_failed_predecessor_publication(&ctx, tmp.path(), SID, &registry, &parent)
                    .await,
            )
        } else {
            None
        };
        let socket = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_ctx = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_ctx,
            server_cancel,
            test_client_count(),
            None,
        ));
        wait_for_socket(&socket).await;
        let (reader, mut writer) = tokio::net::UnixStream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        let mut reader = BufReader::new(reader);
        let init = InitializeParams {
            protocol_version: 1,
            tui_id: Some(OWNER.into()),
            tui_sig: None,
            env: Default::default(),
            client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;
        if let Some(case) = terminal {
            crate::rpc::dispatch::connection_test_support::exercise_unseen_terminal_transport(
                &ctx,
                SID,
                registry.as_ref(),
                (&parent, gate.as_deref().unwrap(), case),
                async |frame| {
                    let encoded = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    writer.write_all(encoded.as_bytes()).await.unwrap();
                },
                async || {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    serde_json::from_str(&line).unwrap()
                },
            )
            .await;
        } else if let Some(case) = ack_failure {
            crate::rpc::dispatch::connection_test_support::exercise_ack_failure_predecessor_transport(
                &ctx, SID, registry.as_ref(), (&parent, &ordinary, &successor), case,
                async |frame| {
                    let encoded = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    writer.write_all(encoded.as_bytes()).await.unwrap();
                },
                async || {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    serde_json::from_str(&line).unwrap()
                },
            ).await;
        } else {
            exercise_failed_predecessor_transport(
                &ctx,
                SID,
                registry.as_ref(),
                (&parent, &ordinary, &successor),
                gate.as_deref().zip(parked),
                async |frame| {
                    let encoded = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    writer.write_all(encoded.as_bytes()).await.unwrap();
                },
                async || {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    serde_json::from_str(&line).unwrap()
                },
            )
            .await;
        }
        cancel.cancel();
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    use crate::rpc::dispatch::connection_test_support::ExternalCancelScenario;

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_failure_delivery_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::Failure).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_notification_settles_without_ack_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::Notification).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_outcome_unknown_delivery_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::OutcomeUnknown).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_teardown_withdraws_delivery_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::Teardown).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_start_queues_behind_failure_delivery_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::Start).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_moved_incarnation_publishes_nothing_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::Moved).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_pre_fence_removal_leaves_goal_untouched_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::PreFenceRemoved).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_pre_fence_reowner_leaves_goal_untouched_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::PreFenceReowned).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_pre_fence_replacement_preserves_successor_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::PreFenceReplaced).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_external_cancel_post_pause_reowner_preserves_ordinary_turn_local_ipc() {
        exercise_external_cancel_delivery_local_ipc(ExternalCancelScenario::PostPauseReowned).await;
    }

    #[cfg(unix)]
    #[allow(clippy::await_holding_lock)]
    async fn exercise_external_cancel_delivery_local_ipc(scenario: ExternalCancelScenario) {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        zeroclaw_log::clear_broadcast_hook();
        let mut logs = zeroclaw_log::subscribe_or_install();
        use crate::rpc::dispatch::connection_test_support::{
            exercise_external_cancel_moved_transport,
            exercise_goal_external_cancel_failure_transport, gate_external_cancel_failure,
            prepare_provider_error_predecessor_fixture, prepare_unsettled_predecessor_fixture,
            refuse_external_cancel_settlement,
        };
        const SID: &str = "external-cancel-failure-local";
        const OWNER: &str = "external-cancel-owner";
        let outcome_unknown = scenario == ExternalCancelScenario::OutcomeUnknown;
        let teardown = scenario == ExternalCancelScenario::Teardown;
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(tmp.path());
        let (registry, parent, ordinary, successor) =
            if outcome_unknown || scenario.authority_change() {
                prepare_unsettled_predecessor_fixture(&mut ctx, tmp.path(), SID, OWNER).await
            } else {
                prepare_provider_error_predecessor_fixture(&mut ctx, tmp.path(), SID, OWNER).await
            };
        let gate = gate_external_cancel_failure(&ctx, tmp.path(), SID, &registry, &parent).await;
        if outcome_unknown {
            refuse_external_cancel_settlement(tmp.path()).await;
        }
        let socket = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_ctx = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_ctx,
            server_cancel,
            test_client_count(),
            None,
        ));
        wait_for_socket(&socket).await;
        let (reader, mut writer) = tokio::net::UnixStream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        let mut reader = BufReader::new(reader);
        let init = InitializeParams {
            protocol_version: 1,
            tui_id: Some(OWNER.into()),
            tui_sig: None,
            env: Default::default(),
            client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;
        let held = if scenario == ExternalCancelScenario::Moved {
            exercise_external_cancel_moved_transport(
                &ctx,
                tmp.path(),
                SID,
                OWNER,
                false,
                registry.as_ref(),
                (&parent, &ordinary, &successor),
                (&gate, &mut logs),
                async |frame| {
                    let encoded = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    writer.write_all(encoded.as_bytes()).await.unwrap();
                },
                async || {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    serde_json::from_str(&line).unwrap()
                },
            )
            .await;
            None
        } else {
            exercise_goal_external_cancel_failure_transport(
                &ctx,
                tmp.path(),
                SID,
                registry.as_ref(),
                (&parent, &ordinary, &successor),
                &gate,
                scenario,
                async |frame| {
                    let encoded = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    writer.write_all(encoded.as_bytes()).await.unwrap();
                },
                async || {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    serde_json::from_str(&line).unwrap()
                },
            )
            .await
        };
        cancel.cancel();
        drop(writer);
        drop(held);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if teardown {
            crate::rpc::dispatch::connection_test_support::assert_external_cancel_teardown(
                registry.as_ref(),
                SID,
                (&ordinary, &successor),
                &mut logs,
            )
            .await;
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        break;
                    }
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_ne!(frame["method"], "session/goal_update", "{frame}");
                    assert!(
                        !(frame["params"]["type"] == "turn_complete"
                            && frame["params"]["outcome"] == "failed"),
                        "{frame}"
                    );
                }
            })
            .await
            .unwrap();
        }
    }

    #[cfg(unix)]
    fn test_ctx_with_event_tx(
        tmp: &std::path::Path,
        event_tx: tokio::sync::broadcast::Sender<serde_json::Value>,
    ) -> Arc<RpcContext> {
        let config = Config {
            data_dir: tmp.to_path_buf(),
            config_path: tmp.join("config.toml"),
            ..Config::default()
        };
        let session_queue = Arc::new(SessionActorQueue::new(4, 10, 60));
        let sessions = Arc::new(SessionStore::new(64, session_queue));
        RpcContext::minimal_with_event_tx(config, sessions, event_tx)
    }

    fn test_client_count() -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(0))
    }

    #[cfg(unix)]
    struct BlockingModelProvider {
        started: Arc<tokio::sync::Notify>,
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl zeroclaw_api::model_provider::ModelProvider for BlockingModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.started.notify_one();
            std::future::pending().await
        }
    }

    #[cfg(unix)]
    impl zeroclaw_api::attribution::Attributable for BlockingModelProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Provider(
                zeroclaw_api::attribution::ProviderKind::Model(
                    zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "blocking-local-test"
        }
    }

    #[cfg(unix)]
    async fn insert_blocking_session(
        ctx: &Arc<RpcContext>,
        session_id: &str,
        started: Arc<tokio::sync::Notify>,
    ) {
        let agent = crate::agent::agent::Agent::builder()
            .model_provider(Box::new(BlockingModelProvider { started }))
            .tools(crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                vec![],
            ))
            .memory(Arc::new(zeroclaw_memory::NoneMemory::new("none")))
            .observer(Arc::new(crate::observability::noop::NoopObserver))
            .tool_dispatcher(Box::new(crate::agent::dispatcher::NativeToolDispatcher))
            .workspace_dir(std::env::temp_dir())
            .build()
            .expect("blocking local test agent should build");
        ctx.sessions
            .insert(
                session_id.to_string(),
                crate::rpc::session::RpcSession::new(
                    agent,
                    "test-agent",
                    std::env::temp_dir().to_str().unwrap(),
                    crate::rpc::types::ChatMode::Chat,
                ),
            )
            .await
            .expect("blocking local test session should insert");
    }

    fn rpc_request<T: serde::Serialize>(method: Method, params: &T, id: u64) -> String {
        let req = JsonRpcRequest::new(
            method.wire_name(),
            serde_json::to_value(params).unwrap(),
            serde_json::Value::Number(id.into()),
        );
        let mut s = serde_json::to_string(&req).unwrap();
        s.push('\n');
        s
    }

    #[cfg(unix)]
    async fn read_result<T: serde::de::DeserializeOwned>(
        reader: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
    ) -> (serde_json::Value, T) {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert!(frame["error"].is_null(), "unexpected RPC error: {frame}");
        let result: T = serde_json::from_value(frame["result"].clone()).unwrap();
        (frame, result)
    }

    #[cfg(unix)]
    async fn do_initialize(
        sock_path: &std::path::Path,
    ) -> (
        tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        let stream = tokio::net::UnixStream::connect(sock_path).await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(read_half);

        let params = InitializeParams {
            protocol_version: 1,
            tui_id: None,
            tui_sig: None,
            env: Default::default(),
            client_capabilities: None,
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &params, 1).as_bytes())
            .await
            .unwrap();

        let (_frame, _result): (_, serde_json::Value) = read_result(&mut reader).await;
        (reader, writer)
    }

    #[cfg(unix)]
    async fn wait_for_socket(path: &std::path::Path) {
        for _ in 0..50 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("socket never appeared at {}", path.display());
    }

    /// Whether a read result means the daemon closed the connection. Linux
    /// resets a Unix socket that closes with unread data in its receive
    /// buffer, so the peer sees `ConnectionReset` where macOS reports end of
    /// stream, and a Windows named pipe reports `BrokenPipe` once the server
    /// closes its end. All of them mean the same thing here.
    fn is_closed_by_peer(read: &std::io::Result<usize>) -> bool {
        match read {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
            ),
        }
    }

    /// Wait for the server-side client count to reach `expected`, or fail with
    /// the value actually observed.
    ///
    /// `run_local_listener` increments the count in its accept loop but
    /// decrements it at the end of the per-connection task, so a disconnect
    /// becomes visible only once the dispatcher has seen EOF and that task has
    /// finished. Waiting a fixed interval assumes that completes within it;
    /// under a loaded test harness it may not.
    #[cfg(unix)]
    async fn wait_for_client_count(count: &Arc<AtomicUsize>, expected: usize) {
        for _ in 0..250 {
            if count.load(Ordering::Relaxed) == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!(
            "client count never reached {expected}; last observed {}",
            count.load(Ordering::Relaxed)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_startup_socket_initialize_handshake_reports_readiness() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(false);
        let readiness = crate::daemon::SocketReadinessReporter::new(move || {
            let _ = ready_tx.send(true);
        });

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(
                server_ctx,
                server_cancel,
                test_client_count(),
                Some(readiness),
            )
            .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            ready_rx.wait_for(|ready| *ready).await.unwrap();
        })
        .await
        .expect("local IPC should report its secured bind");

        wait_for_socket(&sock_path).await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(read_half);

        let init_params = InitializeParams {
            protocol_version: 1,
            tui_id: None,
            tui_sig: None,
            env: Default::default(),
            client_capabilities: None,
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &init_params, 1).as_bytes())
            .await
            .unwrap();

        let (frame, init_result): (_, crate::rpc::types::InitializeResult) =
            read_result(&mut reader).await;

        assert_eq!(frame["jsonrpc"], JSONRPC_VERSION);
        assert_eq!(frame["id"], 1);
        assert_eq!(init_result.protocol_version, 1);
        assert!(!init_result.server_version.is_empty());

        writer
            .write_all(rpc_request(Method::Status, &serde_json::json!({}), 2).as_bytes())
            .await
            .unwrap();

        let (_frame2, status): (_, StatusResult) = read_result(&mut reader).await;
        assert_eq!(status.active_sessions, 0);

        cancel.cancel();
        drop(writer);
        let _ = handle.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_local_initializes_and_executes_one_admin_request() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        // Seed the agent as a publication — the read-only handle the
        // context exposes has no raw write path.
        let mut seeded = ctx.config.snapshot();
        seeded.create_map_key("agents", "local_client").unwrap();
        ctx.config_authority.publish_for_test(seeded);
        let config = ctx.config.read().clone();
        let sock_path = socket_path(&config);
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });
        wait_for_socket(&sock_path).await;

        let value = call_local(&config, "agents/list", serde_json::json!({}))
            .await
            .expect("local administrative call");
        let result: crate::rpc::types::AgentsListResult =
            serde_json::from_value(value).expect("agents/list wire shape");
        assert!(
            result
                .agents
                .iter()
                .any(|agent| agent.alias == "local_client")
        );

        cancel.cancel();
        handle.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_local_classifies_absent_endpoint_as_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: tmp.path().to_path_buf(),
            ..Config::default()
        };

        let error = call_local(&config, "agents/list", serde_json::json!({}))
            .await
            .expect_err("absent endpoint must not look like a protocol failure");
        assert!(matches!(error, LocalRpcCallError::Unavailable { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_status_uses_the_typed_session_goal_response_over_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::insert_immediate_session_with_owner;
        use crate::rpc::types::GoalResponseWire as GoalResponse;
        use crate::rpc::types::SessionGoalResult;

        const SESSION_ID: &str = "goal-local-ipc-transport";
        const TUI_ID: &str = "goal-local-ipc-tui";

        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let mut config = ctx.config.snapshot();
        config.goal.enabled = false;
        ctx.config_authority.publish_for_test(config);
        insert_immediate_session_with_owner(&ctx, tmp.path(), SESSION_ID, TUI_ID).await;
        // Goal commands resolve the control plane before the disabled policy,
        // so give this context its own plane instead of depending on whether
        // an in-process daemon test already installed the process-global one.
        ctx.goal_runtime.install_test_control_plane(
            crate::control_plane::ControlPlaneHandle::open(tmp.path()).unwrap(),
        );

        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = Arc::clone(&ctx);
        let handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });
        wait_for_socket(&sock_path).await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(read_half);
        let init = InitializeParams {
            protocol_version: 1,
            tui_id: Some(TUI_ID.to_owned()),
            tui_sig: None,
            env: Default::default(),
            client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;

        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({
                        "session_id": SESSION_ID,
                        "command": "/goal status",
                    }),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (_, result): (_, SessionGoalResult) = read_result(&mut reader).await;
        assert_eq!(result.response, GoalResponse::Disabled);

        cancel.cancel();
        drop(writer);
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("local IPC listener should stop after cancellation")
            .expect("local IPC listener task should not panic")
            .expect("local IPC listener should stop cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_parent_respects_the_ordinary_daily_limit_over_local_ipc() {
        exercise_ordinary_daily_limit_over_local_ipc(
            "rpc::local::tests::goal_parent_respects_the_ordinary_daily_limit_over_local_ipc",
            crate::rpc::dispatch::connection_test_support::OrdinaryCostLimitGoalCase::Parent,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_verifier_respects_the_ordinary_daily_limit_over_local_ipc() {
        exercise_ordinary_daily_limit_over_local_ipc(
            "rpc::local::tests::goal_verifier_respects_the_ordinary_daily_limit_over_local_ipc",
            crate::rpc::dispatch::connection_test_support::OrdinaryCostLimitGoalCase::Verifier,
        )
        .await;
    }

    #[cfg(unix)]
    async fn exercise_ordinary_daily_limit_over_local_ipc(
        test_name: &str,
        case: crate::rpc::dispatch::connection_test_support::OrdinaryCostLimitGoalCase,
    ) {
        use crate::rpc::dispatch::connection_test_support::{
            OrdinaryCostLimitGoalCase, prepare_ordinary_cost_limit_goal_fixture,
        };
        use crate::rpc::types::{GoalResponseWire as GoalResponse, GoalTaskStatusWire};
        use crate::rpc::types::{SessionGoalResult, SessionGoalUpdate, SessionUpdateEvent};

        if crate::rpc::goal_transport_test_support::run_isolated(test_name).await {
            return;
        }
        const SESSION_ID: &str = "ordinary-cost-limit";
        const TUI_ID: &str = "ordinary-cost-limit-local";

        let tmp = tempfile::tempdir().unwrap();
        let fixture =
            prepare_ordinary_cost_limit_goal_fixture(tmp.path(), TUI_ID, case, false).await;
        let sock_path = fixture.ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = Arc::clone(&fixture.ctx);
        let server = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });
        wait_for_socket(&sock_path).await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(read_half);
        writer
            .write_all(
                rpc_request(
                    Method::Initialize,
                    &InitializeParams {
                        protocol_version: 1,
                        tui_id: Some(TUI_ID.into()),
                        tui_sig: None,
                        env: Default::default(),
                        client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
                        auth_token: None,
                        auth_provider: None,
                    },
                    1,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;

        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({
                        "session_id": SESSION_ID,
                        "command": "/goal start --unlimited complete the bounded fixture",
                    }),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (_, started): (_, SessionGoalResult) = read_result(&mut reader).await;
        let GoalResponse::Started(started) = started.response else {
            panic!("ordinary limit fixture must start a Goal: {started:?}");
        };
        let expected_parent_requests = usize::from(case == OrdinaryCostLimitGoalCase::Verifier);
        let paused = fixture
            .assert_paused(
                &started.task_id,
                started.execution_epoch,
                expected_parent_requests,
            )
            .await;

        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({"session_id": SESSION_ID, "command": "/goal status"}),
                    3,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut core_errors = 0;
        let mut failure_notices = 0;
        let mut candidates = 0;
        let status = loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == 3 {
                let result: SessionGoalResult =
                    serde_json::from_value(frame["result"].clone()).unwrap();
                break result;
            }
            if frame["method"] == "session/update" {
                let event: SessionUpdateEvent =
                    serde_json::from_value(frame["params"].clone()).unwrap();
                if let SessionUpdateEvent::TurnComplete {
                    outcome, content, ..
                } = event
                    && outcome == crate::rpc::types::TurnCompletionOutcome::Failed
                {
                    assert!(content.contains("Budget exceeded"), "{content}");
                    core_errors += 1;
                }
            } else if frame["method"] == "session/goal_update" {
                match serde_json::from_value::<SessionGoalUpdate>(frame["params"].clone()).unwrap()
                {
                    SessionGoalUpdate::VerifiedCandidate { .. } => candidates += 1,
                    SessionGoalUpdate::Failed { .. } => failure_notices += 1,
                    _ => {}
                }
            }
        };
        let GoalResponse::Status(status) = status.response else {
            panic!("status must project the paused Goal");
        };
        assert_eq!(status.task_id, started.task_id);
        assert_eq!(status.status, GoalTaskStatusWire::Paused);
        assert_eq!(core_errors, 1);
        assert_eq!(failure_notices, 0);
        assert_eq!(candidates, expected_parent_requests);

        if case == OrdinaryCostLimitGoalCase::Parent {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SESSION_ID, "command": "/goal resume"}),
                        4,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (_, resumed): (_, SessionGoalResult) = read_result(&mut reader).await;
            let resumed = match resumed.response {
                GoalResponse::Resumed(projection) => projection,
                GoalResponse::Queued(crate::rpc::types::GoalQueuedControlWire::Resume) => {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    crate::rpc::goal_transport_test_support::assert_queued_resume_outcome(
                        serde_json::from_str(&line).unwrap(),
                        SESSION_ID,
                    )
                }
                other => {
                    panic!("an ordinary-limit pause must remain explicitly resumable: {other:?}")
                }
            };
            assert_eq!(resumed.task_id, started.task_id);
            assert!(resumed.execution_epoch > paused.execution_epoch);
            fixture
                .assert_paused(&started.task_id, resumed.execution_epoch, 0)
                .await;

            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SESSION_ID, "command": "/goal status"}),
                        5,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut repeated_core_errors = 0;
            let mut repeated_failure_notices = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                if frame["id"] == 5 {
                    let result: SessionGoalResult =
                        serde_json::from_value(frame["result"].clone()).unwrap();
                    assert!(matches!(result.response, GoalResponse::Status(_)));
                    break;
                }
                if frame["method"] == "session/update" {
                    let event: SessionUpdateEvent =
                        serde_json::from_value(frame["params"].clone()).unwrap();
                    if let SessionUpdateEvent::TurnComplete {
                        outcome, content, ..
                    } = event
                        && outcome == crate::rpc::types::TurnCompletionOutcome::Failed
                    {
                        assert!(content.contains("Budget exceeded"), "{content}");
                        repeated_core_errors += 1;
                    }
                } else if frame["method"] == "session/goal_update"
                    && matches!(
                        serde_json::from_value::<SessionGoalUpdate>(frame["params"].clone())
                            .unwrap(),
                        SessionGoalUpdate::Failed { .. }
                    )
                {
                    repeated_failure_notices += 1;
                }
            }
            assert_eq!(repeated_core_errors, 1);
            assert_eq!(repeated_failure_notices, 0);
        }

        cancel.cancel();
        drop(writer);
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("local IPC listener should stop after cancellation")
            .expect("local IPC listener task should not panic")
            .expect("local IPC listener should stop cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_diagnostics_guard_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_diagnostics_guard_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::Diagnostics,
        )
        .await;
    }

    /// Prove the actual provider/tool loop pauses after persisting the tool
    /// checkpoint, and delivers the error before the typed notice over IPC.
    #[cfg(unix)]
    #[tokio::test]
    async fn identical_output_local_stop_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::identical_output_local_stop_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::LocalStop,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_ask_user_selection_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::goal_ask_user_selection_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::AskUser,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_budget_control_waits_for_the_turn_over_local_ipc() {
        exercise_goal_boundary_over_local_ipc("/goal budget set --tokens 100", None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_delete_closes_the_queued_control_before_the_turn_over_local_ipc() {
        exercise_goal_boundary_over_local_ipc(
            "/goal budget set --tokens 100",
            Some(Method::SessionDelete),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_kill_closes_the_queued_control_before_the_turn_over_local_ipc() {
        exercise_goal_boundary_over_local_ipc(
            "/goal budget set --tokens 100",
            Some(Method::SessionKill),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_start_stays_queued_until_disposal_over_local_ipc() {
        exercise_goal_boundary_over_local_ipc(
            "/goal start --unlimited finish the bounded fixture",
            Some(Method::SessionKill),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_resume_stays_queued_until_disposal_over_local_ipc() {
        for command in ["/goal resume", "/goal resume first line\n\n- second line"] {
            exercise_goal_boundary_over_local_ipc(command, Some(Method::SessionKill)).await;
        }
    }

    #[cfg(unix)]
    async fn exercise_goal_boundary_over_local_ipc(command: &str, disposal_method: Option<Method>) {
        use crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion;
        let completion = disposal_method.map_or(
            GoalBoundaryCompletion::ApplyBudget,
            GoalBoundaryCompletion::Dispose,
        );
        exercise_goal_boundary_completion_over_local_ipc(command, completion).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queued_goal_control_is_withdrawn_on_listener_shutdown_over_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion;
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal budget set --tokens 100",
            GoalBoundaryCompletion::Shutdown,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_replacement_closes_the_queued_control_before_the_turn_over_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion;
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal budget set --tokens 100",
            GoalBoundaryCompletion::Replace,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_budget_waits_for_actual_ordinary_model_turn_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion;
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal budget set --tokens 100",
            GoalBoundaryCompletion::FinishOrdinaryTurn,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_pause_waits_for_actual_goal_parent_local_ipc() {
        exercise_goal_parent_control_over_local_ipc(
            crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase::DirectResume,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_unpriced_usage_preserves_normal_pause_local_ipc() {
        exercise_goal_parent_control_over_local_ipc(
            crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase::UnpricedResume,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_queued_resume_launches_actual_parent_local_ipc() {
        for response in [None, Some("Use option A.\nKeep the safety checks.")] {
            exercise_goal_parent_control_over_local_ipc(crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase::QueuedResume(response)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_queued_start_launches_actual_parent_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase;
        for case in [
            GoalParentAdmissionCase::QueuedStart,
            GoalParentAdmissionCase::QueuedFirstStart,
        ] {
            exercise_goal_parent_control_over_local_ipc(case).await;
        }
    }

    #[cfg(unix)]
    async fn exercise_goal_parent_control_over_local_ipc(
        case: crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase,
    ) {
        exercise_goal_parent_control_ending_over_local_ipc(
            case,
            crate::rpc::dispatch::connection_test_support::GoalParentEnding::DeferredPause,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn registered_goal_rechecks_publication_over_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::QueuedResumeWithIntervening,
            GoalParentEnding::ContinueAfterPublication,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_budget_fence_drains_actual_parent_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase;
        for case in [
            GoalParentAdmissionCase::DirectResume,
            GoalParentAdmissionCase::QueuedResume(None),
        ] {
            exercise_goal_parent_control_ending_over_local_ipc(
                case,
                crate::rpc::dispatch::connection_test_support::GoalParentEnding::BudgetFence,
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_pause_now_fences_actual_parent_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        for case in [
            GoalParentAdmissionCase::DirectResume,
            GoalParentAdmissionCase::QueuedResume(None),
        ] {
            exercise_goal_parent_control_ending_over_local_ipc(
                case,
                GoalParentEnding::ImmediatePause,
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_restart_quiesces_actual_parent_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        for case in [
            GoalParentAdmissionCase::DirectResume,
            GoalParentAdmissionCase::QueuedResume(None),
        ] {
            exercise_goal_parent_control_ending_over_local_ipc(case, GoalParentEnding::Restart)
                .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_client_eof_preserves_actual_parent_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::DirectResume,
            GoalParentEnding::ClientEof,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_pause_now_drain_failure_reports_once_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::DirectResume,
            GoalParentEnding::ImmediatePauseDrainFailure,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_cold_recovery_resumes_same_session_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        for was_paused in [false, true] {
            exercise_goal_parent_control_ending_over_local_ipc(
                GoalParentAdmissionCase::RecoveredResume(was_paused),
                GoalParentEnding::ImmediatePause,
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_pause_now_supersedes_queued_budget_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::DirectResume,
            GoalParentEnding::SupersededBudget,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_cancel_overtakes_queued_resume_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        for response in [None, Some("Use option B.\nKeep the repair bounded.")] {
            exercise_goal_parent_control_ending_over_local_ipc(
                GoalParentAdmissionCase::QueuedResume(response),
                GoalParentEnding::CancelQueuedResume,
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_queued_budget_then_pause_apply_fifo_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::DirectResume,
            GoalParentEnding::BudgetThenPause,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_pause_waits_for_admitted_verifier_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::DirectResume,
            GoalParentEnding::VerifierPause,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_replacement_fences_actual_parent_before_release_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        exercise_goal_parent_control_ending_over_local_ipc(
            GoalParentAdmissionCase::DirectResume,
            GoalParentEnding::Replacement,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_native_llm_task_failure_transparency_local_ipc() {
        run_goal_native_llm_task_transparency_local_ipc(false).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goal_native_sop_cancellation_matches_delegate_local_ipc() {
        run_goal_native_llm_task_transparency_local_ipc(true).await;
    }

    #[cfg(unix)]
    async fn run_goal_native_llm_task_transparency_local_ipc(cancellation_only: bool) {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, NativeLlmTaskScenario, exercise_native_llm_task_failure,
            prepare_held_goal_parent_fixture, prepare_native_llm_task_failure,
        };
        const SID: &str = "goal-native-llm-local";
        const OWNER: &str = "goal-native-llm-owner";
        let cases = if cancellation_only {
            vec![
                (false, false, true, false, false, false, false, true),
                (false, true, false, false, false, false, false, true),
            ]
        } else {
            vec![
                (false, false, false, false, false, false, false, false),
                (true, false, false, false, false, false, false, false),
                (false, true, false, false, false, false, false, false),
                (true, true, false, false, false, false, false, false),
                (false, false, true, false, false, false, false, false),
                (false, false, true, true, false, false, false, false),
                (false, false, false, false, true, false, false, false),
                (false, true, false, false, false, true, false, false),
                (true, false, false, false, false, false, true, false),
                (true, false, true, false, false, false, true, false),
            ]
        };
        let mut cancellation_presentation = None;
        for (
            provider_error,
            delegate,
            sop,
            sop_success,
            tool_success,
            delegate_timeout,
            ordinary,
            cancel_inflight,
        ) in cases
        {
            let tmp = tempfile::tempdir().unwrap();
            let mut ctx = test_ctx(tmp.path());
            let (registry, _parent) = prepare_held_goal_parent_fixture(
                &mut ctx,
                tmp.path(),
                SID,
                OWNER,
                GoalParentAdmissionCase::DirectResume,
            )
            .await;
            let scenario = NativeLlmTaskScenario {
                provider_error,
                delegate,
                sop,
                sop_success,
                tool_success,
                delegate_timeout,
                ordinary,
                cancel_inflight,
            };
            let fixture = prepare_native_llm_task_failure(&ctx, tmp.path(), SID, scenario).await;
            let socket = ctx.config.read().data_dir.join("daemon.sock");
            let cancel = CancellationToken::new();
            let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(false);
            let readiness = crate::daemon::SocketReadinessReporter::new(move || {
                let _ = ready_tx.send(true);
            });
            let server_cancel = cancel.clone();
            let mut server = zeroclaw_spawn::spawn!(run_local_listener(
                Arc::clone(&ctx),
                server_cancel,
                test_client_count(),
                Some(readiness),
            ));
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                tokio::select! {
                    Ok(_) = ready_rx.wait_for(|ready| *ready) => {}
                    outcome = &mut server => panic!("local IPC listener exited before readiness: {outcome:?}"),
                }
            })
            .await
            .expect("local IPC listener should report readiness");
            let (reader, mut writer) = tokio::net::UnixStream::connect(&socket)
                .await
                .unwrap()
                .into_split();
            let mut reader = BufReader::new(reader);
            let init = InitializeParams {
                protocol_version: 1,
                tui_id: Some(OWNER.into()),
                tui_sig: None,
                env: Default::default(),
                client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
                auth_token: None,
                auth_provider: None,
            };
            writer
                .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
                .await
                .unwrap();
            let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;
            let presentation = exercise_native_llm_task_failure(
                registry.as_ref(),
                SID,
                &fixture,
                scenario,
                async |frame| {
                    let encoded = format!("{}\n", serde_json::to_string(&frame).unwrap());
                    writer.write_all(encoded.as_bytes()).await.unwrap();
                },
                async || {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    serde_json::from_str(&line).unwrap()
                },
            )
            .await;
            if let Some(presentation) = presentation {
                if let Some(previous) = &cancellation_presentation {
                    assert_eq!(
                        previous, &presentation,
                        "SOP and delegate cancellation must have the same IPC presentation"
                    );
                } else {
                    cancellation_presentation = Some(presentation);
                }
            }
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        assert_eq!(cancellation_presentation.is_some(), cancellation_only);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_native_event_pressure_and_owned_child_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalParentEnding,
        };
        for ending in [
            GoalParentEnding::EventBurstSuccess,
            GoalParentEnding::EventBurstFailure,
            GoalParentEnding::EventBurstProjectionFailure,
            GoalParentEnding::PreparationFailure,
        ] {
            exercise_goal_parent_control_ending_over_local_ipc(
                GoalParentAdmissionCase::DirectResume,
                ending,
            )
            .await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_disconnect_counts_until_worker_settles_local_ipc() {
        exercise_goal_disconnect_counts_until_worker_settles(HeldVerifierOutcome::Complete).await;
    }

    #[cfg(unix)]
    impl crate::rpc::dispatch::connection_test_support::GoalReattachPeer
        for tokio::io::BufReader<tokio::net::UnixStream>
    {
        async fn write_request(&mut self, method: Method, params: &serde_json::Value, id: u64) {
            self.get_mut()
                .write_all(rpc_request(method, params, id).as_bytes())
                .await
                .unwrap();
        }

        async fn read_frame(&mut self) -> serde_json::Value {
            let mut line = String::new();
            assert_ne!(
                self.read_line(&mut line).await.unwrap(),
                0,
                "IPC peer closed"
            );
            serde_json::from_str(&line).unwrap()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_reply_occurrences_survive_rewrite_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{
            assert_ordinary_reply_occurrences, prepare_ordinary_occurrence,
        };

        for negotiated in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let mut ctx = test_ctx(tmp.path());
            let store = zeroclaw_infra::session_store::SessionStore::new(tmp.path()).unwrap();
            let held = prepare_ordinary_occurrence(&mut ctx, tmp.path(), Arc::new(store)).await;
            let socket = ctx.config.read().data_dir.join("daemon.sock");
            let cancel = CancellationToken::new();
            let server_ctx = Arc::clone(&ctx);
            let server_cancel = cancel.clone();
            let server = zeroclaw_spawn::spawn!(run_local_listener(
                server_ctx,
                server_cancel,
                test_client_count(),
                None,
            ));
            wait_for_socket(&socket).await;
            let mut peer =
                tokio::io::BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
            assert_ordinary_reply_occurrences(&ctx, &mut peer, None, negotiated, &held).await;
            cancel.cancel();
            drop(peer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_reattach_split_final_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{NativeBurstMode, NativeBurstRoute};
        exercise_goal_stream_reattach(
            NativeBurstMode::SplitFinal,
            NativeBurstRoute::Primary,
            false,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_reattach_native_burst_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{NativeBurstMode, NativeBurstRoute};
        exercise_goal_stream_reattach(NativeBurstMode::Reattach, NativeBurstRoute::Primary, false)
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_reconnect_native_burst_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{NativeBurstMode, NativeBurstRoute};
        exercise_goal_stream_reattach(NativeBurstMode::Reattach, NativeBurstRoute::Primary, true)
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_reconnect_native_burst_streaming_fallback_local_ipc() {
        use crate::rpc::dispatch::connection_test_support::{NativeBurstMode, NativeBurstRoute};
        exercise_goal_stream_reattach(
            NativeBurstMode::Reattach,
            NativeBurstRoute::StreamingFallback,
            true,
        )
        .await;
    }

    #[cfg(unix)]
    async fn exercise_goal_stream_reattach(
        mode: crate::rpc::dispatch::connection_test_support::NativeBurstMode,
        route: crate::rpc::dispatch::connection_test_support::NativeBurstRoute,
        reconnect: bool,
    ) {
        use crate::rpc::dispatch::connection_test_support::{
            GoalReattachFixture, GoalReattachPeer, REATTACH_OWNER, REATTACH_SID,
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(tmp.path());
        let fixture = GoalReattachFixture::with_route(&mut ctx, tmp.path(), mode, route).await;
        let socket = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_ctx = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let count = test_client_count();
        let server_count = Arc::clone(&count);
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_ctx,
            server_cancel,
            server_count,
            None
        ));
        wait_for_socket(&socket).await;
        let mut a =
            tokio::io::BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
        a.initialize(&ctx, REATTACH_OWNER, None).await;
        fixture.start(&mut a).await;
        let mut old = if reconnect {
            drop(a);
            tokio::time::timeout(Duration::from_secs(2), async {
                while ctx.tui_registry.departure(REATTACH_OWNER).is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("original IPC transport must detach while parent held");
            tokio::time::timeout(Duration::from_secs(2), async {
                while count.load(Ordering::Acquire) != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("departed IPC issuer must remain counted while held");
            None
        } else {
            Some(a)
        };
        let mut b =
            tokio::io::BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
        b.initialize(
            &ctx,
            if reconnect {
                REATTACH_OWNER
            } else {
                "goal-stream-other-pane"
            },
            None,
        )
        .await;
        fixture
            .finish(&ctx, tmp.path(), &mut b, || {
                if reconnect {
                    // This fixture admits only B after departure. Subtract its
                    // live connection to observe the held issuer's count.
                    assert_eq!(count.load(Ordering::Acquire).checked_sub(1), Some(1));
                }
            })
            .await;
        if let Some(a) = &mut old {
            a.result(Method::Status, serde_json::json!({}), 6).await;
        }
        drop(old);
        drop(b);
        ctx.goal_runtime
            .dispose_session(REATTACH_SID)
            .await
            .unwrap();
        if reconnect {
            tokio::time::timeout(Duration::from_secs(2), async {
                while count.load(Ordering::Acquire) != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("settled issuer and closed IPC successor must drain before cancel");
        }
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if reconnect {
            assert_eq!(count.load(Ordering::Acquire), 0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_pending_recipient_does_not_retain_local_listener_generation() {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, GoalReattachPeer, REATTACH_OWNER, REATTACH_SID,
            prepare_held_goal_parent_fixture,
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(tmp.path());
        // Seed the same owned Chat and a paused Goal without starting a worker.
        let (registry, parent) = prepare_held_goal_parent_fixture(
            &mut ctx,
            tmp.path(),
            REATTACH_SID,
            REATTACH_OWNER,
            GoalParentAdmissionCase::DirectResume,
        )
        .await;
        let socket = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_ctx = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_ctx,
            server_cancel,
            test_client_count(),
            None
        ));
        wait_for_socket(&socket).await;
        let mut peer =
            tokio::io::BufReader::new(tokio::net::UnixStream::connect(&socket).await.unwrap());
        peer.initialize(&ctx, REATTACH_OWNER, None).await;
        let reply = peer
            .result(
                Method::SessionNew,
                serde_json::json!({
                    "session_id": REATTACH_SID, "agent_alias": "test-agent", "chat_mode": "chat",
                }),
                2,
            )
            .await;
        assert_eq!(reply["session_id"], REATTACH_SID);
        let recipient = ctx
            .sessions
            .goal_session_snapshot(REATTACH_SID)
            .await
            .unwrap()
            .goal_recipient;
        let pending = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (active, pending) = recipient.destinations_for_test();
                assert!(
                    active.is_none(),
                    "an idle session cannot have issued a launch target"
                );
                if let Some(pending) = pending {
                    break pending;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an acknowledged resume must offer its pending target");
        let weak_context = Arc::downgrade(&ctx);
        let weak_sessions = Arc::downgrade(&ctx.sessions);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop((peer, recipient, registry, parent, ctx));
        assert!(weak_context.upgrade().is_none());
        assert!(weak_sessions.upgrade().is_none());
        assert!(pending.upgrade().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_disconnect_retires_settled_verifier_failure_local_ipc() {
        exercise_goal_disconnect_counts_until_worker_settles(HeldVerifierOutcome::InvalidVerdict)
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_disconnect_retires_settled_unknown_accounting_local_ipc() {
        exercise_goal_disconnect_counts_until_worker_settles(HeldVerifierOutcome::ProviderError)
            .await;
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum HeldVerifierOutcome {
        Complete,
        InvalidVerdict,
        ProviderError,
    }

    #[cfg(unix)]
    async fn exercise_goal_disconnect_counts_until_worker_settles(outcome: HeldVerifierOutcome) {
        use crate::rpc::dispatch::connection_test_support::{
            GoalParentAdmissionCase, assert_held_parent_and_verifier_usage,
            prepare_held_goal_parent_fixture, prepare_held_goal_verifier,
            prepare_held_goal_verifier_with_response,
        };
        use crate::rpc::types::{GoalResponseWire, SessionGoalResult};
        use zeroclaw_api::task::TaskStatus;
        use zeroclaw_goal::GoalAccountingState;
        use zeroclaw_goal::control::GoalSessionKey;

        const SID: &str = "goal-disconnect";
        const OWNER: &str = "goal-disconnect-owner";
        let directory = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(directory.path());
        let (registry, parent) = prepare_held_goal_parent_fixture(
            &mut ctx,
            directory.path(),
            SID,
            OWNER,
            GoalParentAdmissionCase::DirectResume,
        )
        .await;
        let verifier =
            match outcome {
                HeldVerifierOutcome::Complete => prepare_held_goal_verifier(&ctx).await,
                HeldVerifierOutcome::InvalidVerdict => prepare_held_goal_verifier_with_response(
                    &ctx,
                    Some(r#"{"decision":"unrecognized","reason":"Fixture verdict","blockers":[]}"#),
                )
                .await,
                HeldVerifierOutcome::ProviderError => {
                    prepare_held_goal_verifier_with_response(&ctx, None).await
                }
            };
        let count = test_client_count();
        let socket = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_ctx = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let server_count = Arc::clone(&count);
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_ctx,
            server_cancel,
            server_count,
            None,
        ));
        wait_for_socket(&socket).await;
        let (reader, mut writer) = tokio::net::UnixStream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        let mut reader = tokio::io::BufReader::new(reader);
        let init = InitializeParams {
            protocol_version: 1,
            tui_id: Some(OWNER.into()),
            tui_sig: None,
            env: Default::default(),
            client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;
        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({
                        "session_id": SID, "command": "/goal resume",
                    }),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (_, result): (_, SessionGoalResult) = read_result(&mut reader).await;
        assert!(matches!(result.response, GoalResponseWire::Resumed(_)));
        tokio::time::timeout(Duration::from_secs(2), parent.turn.started.notified())
            .await
            .unwrap();
        drop(writer);
        drop(reader);
        tokio::time::timeout(Duration::from_secs(2), async {
            while ctx.tui_registry.departure(OWNER).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("observer must detach while parent is held");
        assert_eq!(count.load(Ordering::Relaxed), 1);
        parent.turn.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), verifier.turn.started.notified())
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 1);
        verifier.turn.release.notify_one();
        wait_for_client_count(&count, 0).await;

        let key = GoalSessionKey::zero_code(SID).unwrap().durable_id();
        let task = registry
            .current_goal_for_session(&key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            task.status,
            if outcome == HeldVerifierOutcome::Complete {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            }
        );
        assert!(
            ctx.session_backend
                .as_ref()
                .unwrap()
                .load(&format!("rpc_{SID}"))
                .iter()
                .any(|message| message.role == "assistant" && message.content == "ordinary answer")
        );
        let goal = registry.get_goal_task(&task.id).await.unwrap().unwrap();
        assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
        let ledger_path = directory.path().join("state/costs.jsonl");
        let ledger = tokio::fs::read_to_string(&ledger_path).await.unwrap();
        if outcome == HeldVerifierOutcome::ProviderError {
            assert_eq!(goal.accounting_state, GoalAccountingState::OutcomeUnknown);
            let mut rows = ledger.lines();
            let row: zeroclaw_config::cost::types::CostRecord =
                serde_json::from_str(rows.next().unwrap()).unwrap();
            assert_eq!(row.task_id.as_deref(), Some(task.id.as_str()));
            assert_eq!(row.usage.total_tokens, 3);
            assert!(rows.next().is_none(), "unknown usage must not be invented");
        } else {
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            assert_held_parent_and_verifier_usage(directory.path(), &task.id).await;
        }
        let generation = ctx.sessions.get_generation(SID).await.unwrap();
        let _lifecycle = ctx
            .sessions
            .lock_goal_lifecycle(SID, generation)
            .await
            .unwrap();
        let supervisor = ctx.goal_runtime.supervisor(SID).await.unwrap();
        assert!(supervisor.worker_completed_for_session(&key).await);
        assert!(ctx.goal_runtime.can_retire_session_goal(SID).await.unwrap());
        assert!(ctx.goal_runtime.supervisor(SID).await.is_none());
        assert!(!supervisor.worker_completed_for_session(&key).await);
        assert_eq!(
            serde_json::to_value(registry.current_goal_for_session(&key).await.unwrap()).unwrap(),
            serde_json::to_value(Some(task)).unwrap(),
            "orphan retirement cannot change the durable Goal",
        );
        assert_eq!(
            registry.get_goal_task(&goal.task_id).await.unwrap(),
            Some(goal),
        );
        assert_eq!(
            tokio::fs::read_to_string(ledger_path).await.unwrap(),
            ledger
        );
        verifier.finish().await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    async fn exercise_goal_parent_control_ending_over_local_ipc(
        case: crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase,
        ending: crate::rpc::dispatch::connection_test_support::GoalParentEnding,
    ) {
        use crate::rpc::dispatch::connection_test_support::{
            GoalBudgetEvents, GoalParentEnding, GoalParentPauseEvents,
            prepare_goal_budget_verifier, prepare_held_goal_parent_fixture,
        };
        use crate::rpc::types::SessionGoalResult;
        use crate::rpc::types::{
            GoalAccountingStateWire, GoalPauseReasonWire, GoalPendingActionWire,
            GoalQueuedControlWire as GoalQueuedControl, GoalResponseWire as GoalResponse,
            GoalTaskStatusWire,
        };
        use zeroclaw_goal::control::GoalSessionKey;
        use zeroclaw_goal::{GoalAccountingState, GoalPauseReason};

        const SID: &str = "goal-local-parent";
        const OWNER: &str = "goal-local-owner";
        let budget_fence = ending == GoalParentEnding::BudgetFence;
        let supersession = ending == GoalParentEnding::SupersededBudget;
        let fifo = ending == GoalParentEnding::BudgetThenPause;
        let verifier_pause = ending == GoalParentEnding::VerifierPause;
        let drain_failure = ending == GoalParentEnding::ImmediatePauseDrainFailure;
        let immediate = ending == GoalParentEnding::ImmediatePause || drain_failure || supersession;
        let restart = ending == GoalParentEnding::Restart;
        let replacement = ending == GoalParentEnding::Replacement;
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(tmp.path());
        if replacement {
            crate::rpc::dispatch::connection_test_support::prepare_goal_replacement_fixture(
                &mut ctx,
                tmp.path(),
            );
            // An ACP replacement builds the agent's configured memory and then
            // discards it (`exclude_memory`). Disable that backend so this ordering
            // test's deadline does not also time an unrelated memory startup; the
            // WSS and queued-control replacement tests keep the default backend.
            let mut config = ctx.config.snapshot();
            config
                .agents
                .get_mut("test-agent")
                .expect("replacement fixture configures test-agent")
                .memory
                .backend = zeroclaw_config::multi_agent::MemoryBackendKind::None;
            ctx.config_authority.publish_for_test(config);
            assert_eq!(
                zeroclaw_memory::configured_memory_backend(
                    &ctx.config.snapshot(),
                    Some("test-agent")
                ),
                "none",
            );
        }
        let (registry, parent) =
            prepare_held_goal_parent_fixture(&mut ctx, tmp.path(), SID, OWNER, case).await;
        let burst = if matches!(
            ending,
            GoalParentEnding::EventBurstSuccess
                | GoalParentEnding::EventBurstFailure
                | GoalParentEnding::EventBurstProjectionFailure
        ) {
            Some(
                crate::rpc::dispatch::connection_test_support::prepare_native_burst_fixture(
                    &ctx,
                    tmp.path(),
                    SID,
                    &parent,
                    ending == GoalParentEnding::EventBurstFailure,
                )
                .await,
            )
        } else {
            None
        };
        if ending == GoalParentEnding::EventBurstProjectionFailure {
            *ctx.goal_runtime
                .test_parent_projection_failure
                .lock()
                .unwrap() = Some(SID.into());
        }
        if ending == GoalParentEnding::PreparationFailure {
            crate::rpc::dispatch::connection_test_support::prepare_native_prefix_failure(&ctx, SID)
                .await;
        }
        let verifier_server = if budget_fence {
            Some(prepare_goal_budget_verifier(&ctx).await)
        } else {
            None
        };
        let fifo_verifier_server = if fifo {
            Some(prepare_goal_budget_verifier(&ctx).await)
        } else {
            None
        };
        let turn = &parent.turn;
        let held_verifier = if verifier_pause
            || replacement
            || ending == GoalParentEnding::ContinueAfterPublication
        {
            Some(
                crate::rpc::dispatch::connection_test_support::prepare_held_goal_verifier(&ctx)
                    .await,
            )
        } else {
            None
        };
        let key = GoalSessionKey::zero_code(SID).unwrap().durable_id();
        let response = case.response();
        let predecessor = case.predecessor(registry.as_ref(), &key).await;
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_ctx = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_ctx,
            server_cancel,
            test_client_count(),
            None,
        ));
        wait_for_socket(&sock_path).await;
        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(reader);
        let init = InitializeParams {
            protocol_version: 1,
            tui_id: Some(OWNER.into()),
            tui_sig: None,
            env: Default::default(),
            client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
            auth_token: None,
            auth_provider: None,
        };
        let command = case.command();
        writer
            .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;
        if matches!(
            case,
            crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase::RecoveredResume(
                _
            )
        ) {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionNew,
                        &serde_json::json!({
                            "session_id": SID, "agent_alias": "test-agent", "chat_mode": "chat"
                        }),
                        3,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (frame, opened): (_, crate::rpc::types::SessionNewResult) =
                tokio::time::timeout(Duration::from_secs(5), read_result(&mut reader))
                    .await
                    .unwrap();
            assert_eq!(frame["id"], 3);
            assert_eq!(opened.session_id, SID);
            assert_eq!(opened.message_count, 2);
            parent.attach_recovered_provider(&ctx, SID).await;
            assert_eq!(
                serde_json::to_value(registry.current_goal_for_session(&key).await.unwrap())
                    .unwrap(),
                serde_json::to_value(&predecessor).unwrap()
            );
        }
        let generation = ctx.sessions.get_generation(SID).await.unwrap();
        if let Some(ordinary) = &parent.ordinary {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionPrompt,
                        &serde_json::json!({"session_id": SID, "prompt": "ordinary work"}),
                        4,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), ordinary.started.notified())
                .await
                .expect("ordinary model call must be in flight before Goal control");
        }
        let commit_pause = if ending == GoalParentEnding::ContinueAfterPublication {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *ctx.goal_runtime.test_deferred_commit_pause.lock().unwrap() =
                Some(crate::rpc::goal::GoalTestDeferredCommitPause {
                    session_id: SID.into(),
                    entered: entered.clone(),
                    release: release.clone(),
                });
            Some((entered, release))
        } else {
            None
        };
        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({"session_id": SID, "command": command}),
                    5,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (_, resumed): (_, SessionGoalResult) =
            tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                .await
                .expect("resume must respond before starting Goal work");
        let mut events = GoalParentPauseEvents::new(case);
        events.reload_pause = restart.then_some(false);
        assert_eq!(
            resumed.resume_wait,
            case.queued()
                .filter(|control| *control == GoalQueuedControl::Resume)
                .map(|_| crate::rpc::types::GoalResumeWaitWire::BusySession)
        );
        if let Some(control) = case.queued() {
            assert_eq!(resumed.response, GoalResponse::Queued(control));
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 0);
            let waiting = registry.current_goal_for_session(&key).await.unwrap();
            assert_eq!(
                serde_json::to_value(&waiting).unwrap(),
                serde_json::to_value(&predecessor).unwrap()
            );
            case.assert_intent(
                tmp.path(),
                &key,
                predecessor.as_ref(),
                &parent.boot_id,
                "pending",
            )
            .await;
            let ordinary = parent.ordinary.as_ref().unwrap();
            assert!(
                !ordinary
                    .completed
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert!(!ordinary.exited.load(std::sync::atomic::Ordering::Acquire));
            assert!(ctx.sessions.has_inflight_turn(SID));
            if ending == GoalParentEnding::CancelQueuedResume {
                use crate::rpc::dispatch::connection_test_support::CancelledResumeEvents;
                let mut cancelled_events = CancelledResumeEvents::default();
                writer
                    .write_all(
                        rpc_request(
                            Method::SessionGoal,
                            &serde_json::json!({"session_id": SID, "command": "/goal cancel"}),
                            24,
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while cancelled_events.cancelled.is_none() {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                        cancelled_events.observe(&serde_json::from_str(&line).unwrap(), SID);
                    }
                })
                .await
                .expect("cancel must fence without waiting for the ordinary turn");
                assert!(
                    !ordinary
                        .completed
                        .load(std::sync::atomic::Ordering::Acquire)
                );
                assert!(!ordinary.exited.load(std::sync::atomic::Ordering::Acquire));
                assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 0);
                ordinary.release.notify_one();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !cancelled_events.settled() {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                        cancelled_events.observe(&serde_json::from_str(&line).unwrap(), SID);
                    }
                })
                .await
                .expect("cancelled queued resume must publish its terminal result");
                crate::rpc::dispatch::connection_test_support::assert_cancelled_queued_resume(
                    &ctx,
                    tmp.path(),
                    SID,
                    predecessor.as_ref().unwrap(),
                    &parent,
                    &cancelled_events,
                )
                .await;
                assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
                let terminal = registry
                    .current_goal_for_session(&key)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(terminal.id, predecessor.as_ref().unwrap().id);
                assert_eq!(terminal.status, zeroclaw_api::task::TaskStatus::Cancelled);
                cancel.cancel();
                drop(writer);
                tokio::time::timeout(Duration::from_secs(2), server)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                return;
            }
            ordinary.release.notify_one();
            if let Some((entered, release)) = commit_pause {
                tokio::time::timeout(Duration::from_secs(2), entered.notified())
                    .await
                    .expect("deferred control must hold its session boundary");
                writer
                    .write_all(
                        rpc_request(
                            Method::SessionPrompt,
                            &serde_json::json!({"session_id": SID, "prompt": "intervening work"}),
                            6,
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(2), async {
                    while ctx.sessions.session_queue.queue_depth(SID).await < 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the real ordinary prompt must queue after the control");
                release.notify_one();
            }
            let mut ordinary_text = String::new();
            let mut ordinary_ack = false;
            let mut ordinary_completed = false;
            tokio::time::timeout(Duration::from_secs(2), async {
                while !events.announced {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["id"] == 4 {
                        crate::rpc::dispatch::connection_test_support::assert_ordinary_prompt_acknowledgement(&frame, SID);
                        ordinary_ack = true;
                    } else if frame["method"] == "session/update" && !ordinary_completed {
                        ordinary_completed |= crate::rpc::dispatch::connection_test_support::observe_ordinary_turn_update(&frame, SID, &mut ordinary_text);
                    } else {
                        assert!(ordinary_ack && ordinary_completed, "ordinary turn must finish before Goal launch: {frame}");
                        assert!(events.observe(&frame, SID).is_none());
                    }
                }
            })
            .await
            .expect("queued start/resume must publish before parent events");
            assert_eq!(ordinary_text, "ordinary answer");
            assert_eq!(ordinary.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            assert!(
                ordinary
                    .completed
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            if let Some(intervening) = &parent.intervening {
                tokio::time::timeout(Duration::from_secs(2), intervening.started.notified())
                    .await
                    .expect("the queued ordinary prompt must acquire the session");
                tokio::time::timeout(Duration::from_secs(2), async {
                    while ctx.sessions.session_queue.queue_depth(SID).await < 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("registered Goal must wait for the session");
                let captured = ctx.config.revision();
                let mut config = ctx.config.snapshot();
                config.goal.include_channel_turn_context =
                    !config.goal.include_channel_turn_context;
                config.validate().unwrap();
                ctx.config_authority.publish_for_test(config);
                assert!(ctx.config.revision().succeeds_within_epoch(&captured));
                intervening.release.notify_one();
            }
        } else {
            assert!(matches!(resumed.response, GoalResponse::Resumed(_)));
            events.announced = true;
        }
        if ending == GoalParentEnding::PreparationFailure {
            let mut failure=crate::rpc::dispatch::connection_test_support::NativePreparationFailureEvents::default();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if failure.observe(&frame) {
                        break;
                    }
                }
            })
            .await
            .expect("original preparation error must reach the real local IPC boundary");
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 0);
            assert_eq!(
                registry
                    .current_goal_for_session(&key)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                zeroclaw_api::task::TaskStatus::Failed
            );
            ctx.goal_runtime.dispose_session(SID).await.unwrap();
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        tokio::time::timeout(Duration::from_secs(2), turn.started.notified())
            .await
            .expect("start/resume must launch the actual Goal parent call");
        parent.assert_resume_input(response);
        if ending == GoalParentEnding::ContinueAfterPublication {
            let verifier = held_verifier.unwrap();
            turn.release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), verifier.turn.started.notified())
                .await
                .expect("the continued Goal must reach its verifier");
            verifier.turn.release.notify_one();
            let mut intervening_text = String::new();
            let mut intervening_ack = false;
            let mut intervening_done = false;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert!(frame["error"].is_null(), "{frame}");
                    if frame["id"] == 6 {
                        crate::rpc::dispatch::connection_test_support::assert_ordinary_prompt_acknowledgement(&frame, SID);
                        intervening_ack = true;
                    } else if frame["method"] == "session/update" && !intervening_done {
                        intervening_done |= crate::rpc::dispatch::connection_test_support::observe_ordinary_turn_update(&frame, SID, &mut intervening_text);
                    }
                    if frame["method"] == "session/goal_update" {
                        let update: crate::rpc::types::SessionGoalUpdate =
                            serde_json::from_value(frame["params"].clone()).unwrap();
                        match update {
                            crate::rpc::types::SessionGoalUpdate::Completed { session_id } => {
                                assert_eq!(session_id, SID);
                                break;
                            }
                            crate::rpc::types::SessionGoalUpdate::VerifiedCandidate { .. } => {}
                            other => panic!("unexpected Goal disposition: {other:?}"),
                        }
                    }
                }
            })
            .await
            .expect("the continued Goal must complete");
            assert!(intervening_ack && intervening_done);
            assert_eq!(intervening_text, "ordinary answer");
            let task = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(task.id, predecessor.as_ref().unwrap().id);
            assert_eq!(task.status, zeroclaw_api::task::TaskStatus::Completed);
            crate::rpc::dispatch::connection_test_support::assert_held_parent_and_verifier_usage(
                tmp.path(),
                &task.id,
            )
            .await;
            let backend = Arc::clone(ctx.session_backend.as_ref().unwrap());
            let history = tokio::task::spawn_blocking(move || backend.load(&format!("rpc_{SID}")))
                .await
                .unwrap();
            crate::rpc::dispatch::connection_test_support::assert_resume_history(&history, case);
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            verifier.finish().await;
            ctx.goal_runtime.dispose_session(SID).await.unwrap();
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if ending == GoalParentEnding::ClientEof {
            let before = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            let extension = registry.get_goal_task(&before.id).await.unwrap().unwrap();
            assert_eq!(before.status, zeroclaw_api::task::TaskStatus::Running);
            drop(writer);
            drop(reader);
            tokio::time::timeout(Duration::from_secs(2), async {
                while ctx
                    .tui_registry
                    .list()
                    .iter()
                    .any(|entry| entry.tui_id == OWNER)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect(
                "actual IPC EOF must finish connection teardown without draining the Goal parent",
            );
            assert_eq!(
                serde_json::to_value(
                    registry
                        .current_goal_for_session(&key)
                        .await
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                serde_json::to_value(&before).unwrap(),
            );
            assert_eq!(
                registry.get_goal_task(&before.id).await.unwrap().unwrap(),
                extension
            );
            assert!(!turn.exited.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            // Only this separate, explicit restart is allowed to fence and
            // drain the parent retained across the preceding pure EOF.
            let quiesce = parent.begin_restart(registry.as_ref(), &before).await;
            turn.release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), quiesce)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let settled = registry.get_goal_task(&before.id).await.unwrap().unwrap();
            assert_eq!(settled.pause_reason, Some(GoalPauseReason::DaemonRestart));
            assert_eq!(settled.accounting_state, GoalAccountingState::Complete);
            assert!(settled.pending_call_id.is_none() && settled.pending_call_epoch.is_none());
            crate::rpc::dispatch::connection_test_support::assert_held_goal_usage(
                tmp.path(),
                &before.id,
            )
            .await;
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if let Some(burst) = burst {
            let mut typed =
                crate::rpc::dispatch::connection_test_support::NativeBurstEvents::default();
            if ending == GoalParentEnding::EventBurstSuccess {
                writer
                    .write_all(
                        rpc_request(
                            Method::SessionGoal,
                            &serde_json::json!({"session_id":SID,"command":"/goal pause"}),
                            40,
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                        let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                        if frame["id"] == 40 {
                            let queued: SessionGoalResult =
                                serde_json::from_value(frame["result"].clone()).unwrap();
                            assert_eq!(
                                queued.response,
                                GoalResponse::Queued(GoalQueuedControl::Pause)
                            );
                            break;
                        }
                        assert!(!typed.observe(&frame, SID, ending));
                    }
                })
                .await
                .expect("typed event pressure must drain while the parent is held");
            }
            turn.release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if typed.observe(&frame, SID, ending) {
                        break;
                    }
                }
            })
            .await
            .expect("buffered tail and native terminal outcome must drain");
            typed.assert_complete(ending);
            let task = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            burst.assert_child_and_ledger(tmp.path(), &task.id).await;
            ctx.goal_runtime.dispose_session(SID).await.unwrap();
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if case.queued().is_some() {
            case.assert_intent(
                tmp.path(),
                &key,
                predecessor.as_ref(),
                &parent.boot_id,
                "applied",
            )
            .await;
        }
        if verifier_pause && let Some(verifier) = &held_verifier {
            turn.release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), verifier.turn.started.notified())
                .await
                .expect("the real verifier call must be admitted");
        }
        let before = registry
            .current_goal_for_session(&key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.status, zeroclaw_api::task::TaskStatus::Running);
        let query_extension = registry.get_goal_task(&before.id).await.unwrap().unwrap();
        for (id, command) in [
            (20, "/goal status"),
            (21, "/goal budget"),
            (22, "/goal help"),
        ] {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({
                            "session_id": SID, "command": command
                        }),
                        id,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let result: SessionGoalResult = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["id"] == id {
                        assert!(frame["error"].is_null(), "{frame}");
                        break serde_json::from_value(frame["result"].clone()).unwrap();
                    }
                    assert!(events.observe(&frame, SID).is_none());
                }
            })
            .await
            .expect("read-only Goal query must reply while the parent is held");
            crate::rpc::dispatch::connection_test_support::assert_held_goal_query(
                command,
                &result.response,
                &before,
                &query_extension,
            );
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            assert_eq!(
                turn.completed.load(std::sync::atomic::Ordering::Acquire),
                verifier_pause
            );
            assert_eq!(
                turn.exited.load(std::sync::atomic::Ordering::Acquire),
                verifier_pause
            );
        }
        assert_eq!(
            registry.get_goal_task(&before.id).await.unwrap().unwrap(),
            query_extension
        );
        assert_eq!(
            serde_json::to_value(
                registry
                    .current_goal_for_session(&key)
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        if case.queued().is_some() {
            case.assert_intent(
                tmp.path(),
                &key,
                predecessor.as_ref(),
                &parent.boot_id,
                "applied",
            )
            .await;
        }
        if case.queued() == Some(GoalQueuedControl::Start) {
            assert_eq!(before.execution_epoch, 1);
            if let Some(predecessor) = &predecessor {
                assert_ne!(before.id, predecessor.id);
            }
        }
        if replacement {
            use crate::rpc::dispatch::connection_test_support::{
                assert_running_goal_replacement_completed, assert_running_goal_replacement_fence,
            };
            writer
                .write_all(
                    rpc_request(
                        Method::SessionNew,
                        &serde_json::json!({
                            "agent_alias": "test-agent", "session_id": SID, "chat_mode": "acp",
                            "cwd": tmp.path(), "keep_siblings": true,
                        }),
                        2,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            assert_running_goal_replacement_fence(
                &ctx,
                registry.as_ref(),
                SID,
                generation,
                &before,
                &parent,
            )
            .await;
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            turn.release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["id"] == 2 {
                        assert!(frame["error"].is_null(), "{frame}");
                        break;
                    }
                    assert!(events.observe(&frame, SID).is_none());
                }
            })
            .await
            .expect("replacement must complete after parent settlement");
            assert_eq!(events.candidates, ["ordinary answer"]);
            assert_running_goal_replacement_completed(
                &ctx,
                registry.as_ref(),
                tmp.path(),
                SID,
                generation,
                &before,
                &parent,
            )
            .await;
            let disposition_store = ctx
                .goal_runtime
                .current_control_plane()
                .unwrap()
                .session_dispositions()
                .unwrap();
            assert!(
                disposition_store
                    .session_disposition(&key)
                    .unwrap()
                    .is_none(),
                "successful replacement must clear its disposition row"
            );
            let verifier = held_verifier.unwrap();
            assert_eq!(
                verifier
                    .turn
                    .calls
                    .load(std::sync::atomic::Ordering::Acquire),
                0
            );
            verifier.finish().await;
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        let restarting = if restart {
            Some(parent.begin_restart(registry.as_ref(), &before).await)
        } else {
            None
        };
        if supersession || fifo {
            events.expect_superseded_budget = supersession;
            events.queued_budget_limit = fifo.then_some(7);
            let budget_command = if fifo {
                "/goal budget set --tokens 7"
            } else {
                "/goal budget set --tokens 1"
            };
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": budget_command}),
                        23,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (frame, result): (_, SessionGoalResult) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .unwrap();
            assert_eq!(frame["id"], 23);
            assert_eq!(
                result.response,
                GoalResponse::Queued(GoalQueuedControl::Budget)
            );
            assert_eq!(
                registry.get_goal_task(&before.id).await.unwrap().unwrap(),
                query_extension
            );
            crate::rpc::dispatch::connection_test_support::assert_budget_intent_state(
                tmp.path(),
                &key,
                &before,
                "pending",
            )
            .await;
        }
        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({"session_id": SID, "command": ending.command()}),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let queued: SessionGoalResult = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                if frame["id"] == 2 {
                    assert!(frame["error"].is_null(), "{frame}");
                    break serde_json::from_value(frame["result"].clone()).unwrap();
                }
                assert!(events.observe(&frame, SID).is_none());
            }
        })
        .await
        .expect("control must acknowledge during the parent call");
        if restart {
            let GoalResponse::Status(status) = &queued.response else {
                panic!("restart status must be directly observable");
            };
            assert_eq!(status.task_id, before.id);
            assert_eq!(status.status, GoalTaskStatusWire::Paused);
            assert_eq!(
                status.pause_reason,
                Some(GoalPauseReasonWire::DaemonRestart)
            );
            assert!(!status.resumable);
        } else {
            assert_eq!(
                queued.response,
                if immediate {
                    GoalResponse::TransitionPending(GoalPendingActionWire::Pause)
                } else {
                    GoalResponse::Queued(if budget_fence {
                        GoalQueuedControl::Budget
                    } else {
                        GoalQueuedControl::Pause
                    })
                }
            );
        }
        assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(
            turn.completed.load(std::sync::atomic::Ordering::Acquire),
            verifier_pause
        );
        if drain_failure {
            let audit = rusqlite::Connection::open(tmp.path().join("control_plane.db")).unwrap();
            assert_eq!(
                audit
                    .execute("DELETE FROM goal_tasks WHERE task_id = ?1", [&before.id])
                    .unwrap(),
                1
            );
            turn.release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["method"] == "session/goal_update" {
                        assert_eq!(
                            frame["params"],
                            serde_json::json!({"command_failed": {"session_id": SID}})
                        );
                        break;
                    }
                    assert_eq!(frame["method"], "session/update", "{frame}");
                }
            })
            .await
            .expect("drain failure must follow the immediate acknowledgement");
            let after = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.status, zeroclaw_api::task::TaskStatus::Paused);
            assert_eq!(after.execution_epoch, before.execution_epoch + 1);
            assert_eq!(after.id, before.id);
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal status"}),
                        5,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let next: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(next["id"], 5, "no duplicate drain final: {next}");
            assert!(
                !next["error"].is_null(),
                "missing extension must still refuse status"
            );
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        assert_eq!(
            turn.exited.load(std::sync::atomic::Ordering::Acquire),
            verifier_pause
        );
        if let Some(verifier) = &held_verifier {
            assert_eq!(
                verifier
                    .turn
                    .calls
                    .load(std::sync::atomic::Ordering::Acquire),
                1
            );
            assert!(
                !verifier
                    .turn
                    .completed
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert_eq!(events.candidates, ["ordinary answer"]);
            assert_eq!(
                registry.get_goal_task(&before.id).await.unwrap().unwrap(),
                query_extension
            );
            crate::rpc::dispatch::connection_test_support::assert_pause_intent_state(
                tmp.path(),
                &key,
                &before,
                "pending",
            )
            .await;
        }
        let queued_task = registry
            .current_goal_for_session(&key)
            .await
            .unwrap()
            .unwrap();
        if immediate || restart {
            assert_eq!(queued_task.id, before.id);
            assert_eq!(queued_task.status, zeroclaw_api::task::TaskStatus::Paused);
            assert_eq!(queued_task.execution_epoch, before.execution_epoch + 1);
            let fenced = registry.get_goal_task(&before.id).await.unwrap().unwrap();
            assert_eq!(
                fenced.pause_reason,
                Some(if restart {
                    GoalPauseReason::DaemonRestart
                } else {
                    GoalPauseReason::OperatorPaused
                })
            );
            assert_eq!(fenced.pending_call_id, query_extension.pending_call_id);
            assert_eq!(fenced.pending_call_epoch, Some(before.execution_epoch));
        } else {
            assert_eq!(
                serde_json::to_value(&queued_task).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
        }
        if budget_fence {
            assert_eq!(
                registry
                    .get_goal_task(&before.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .effective_token_limit,
                Some(10)
            );
        }
        if fifo {
            assert_eq!(
                registry.get_goal_task(&before.id).await.unwrap().unwrap(),
                query_extension
            );
            crate::rpc::dispatch::connection_test_support::assert_budget_then_pause_intents(
                tmp.path(),
                &key,
                &before,
                "pending",
            )
            .await;
        }
        if let Some(verifier) = &held_verifier {
            verifier.turn.release.notify_one();
        } else {
            turn.release.notify_one();
        }
        if let Some(verifier_server) = verifier_server {
            let mut budget_events = GoalBudgetEvents::with_parent_text(events.text);
            tokio::time::timeout(Duration::from_secs(2), async {
                while !budget_events.settled() {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame = serde_json::from_str(&line).unwrap();
                    budget_events.observe(&frame, SID);
                }
            })
            .await
            .expect("budget update and ordinary refusal must both be observable");
            assert_eq!(budget_events.text, "ordinary answer");
            let scope = zeroclaw_goal::GoalExecutionScope::new(
                before.id.clone(),
                key.clone(),
                before.execution_epoch,
            )
            .unwrap();
            let supervisor = ctx.goal_runtime.supervisor(SID).await.unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(2), supervisor.drain(&scope))
                .await
                .expect("original worker must drain after pausing for budget")
                .unwrap();
            assert_eq!(outcome, zeroclaw_goal::GoalExecutionOutcome::BudgetPaused);
            let paused = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(paused.id, before.id);
            assert_eq!(paused.status, zeroclaw_api::task::TaskStatus::Paused);
            assert_eq!(paused.execution_epoch, before.execution_epoch + 1);
            let goal = registry.get_goal_task(&before.id).await.unwrap().unwrap();
            assert_eq!(goal.pause_reason, Some(GoalPauseReason::BudgetExhausted));
            assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
            assert_eq!(goal.effective_token_limit, Some(1));
            assert!(goal.pending_call_id.is_none() && goal.pending_call_epoch.is_none());
            crate::rpc::dispatch::connection_test_support::assert_held_goal_usage(
                tmp.path(),
                &before.id,
            )
            .await;
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            assert!(
                verifier_server
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
            let backend = Arc::clone(ctx.session_backend.as_ref().unwrap());
            let history = tokio::task::spawn_blocking(move || backend.load(&format!("rpc_{SID}")))
                .await
                .unwrap();
            crate::rpc::dispatch::connection_test_support::assert_resume_history(&history, case);
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
            writer.write_all(rpc_request(
                Method::SessionGoal,
                &serde_json::json!({"session_id": SID, "command": "/goal budget set --tokens 10"}),
                7,
            ).as_bytes()).await.unwrap();
            let (frame, raised): (_, SessionGoalResult) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .expect("raising a paused budget must acknowledge promptly");
            assert_eq!(frame["id"], 7);
            let GoalResponse::BudgetUpdated(raised) = raised.response else {
                panic!("paused budget change must return BudgetUpdated");
            };
            assert_eq!(raised.task_id, before.id);
            assert_eq!(raised.status, GoalTaskStatusWire::Paused);
            assert_eq!(raised.execution_epoch, paused.execution_epoch);
            assert_eq!(raised.token_limit, Some(10));
            assert_eq!(
                raised.pause_reason,
                Some(GoalPauseReasonWire::BudgetExhausted)
            );
            assert!(raised.resumable);
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal resume"}),
                        8,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (frame, resumed): (_, SessionGoalResult) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .expect("explicit recovery must publish before new parent events");
            assert_eq!(frame["id"], 8);
            let GoalResponse::Resumed(resumed) = resumed.response else {
                panic!("budget recovery must explicitly resume the existing Goal");
            };
            assert_eq!(resumed.task_id, before.id);
            assert_eq!(resumed.status, GoalTaskStatusWire::Running);
            assert_eq!(resumed.execution_epoch, paused.execution_epoch + 1);
            tokio::time::timeout(Duration::from_secs(2), turn.started.notified())
                .await
                .expect("explicit resume must admit the second Goal parent request");
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 2);
            assert_eq!(
                parent
                    .messages
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|message| {
                        message.role == "assistant"
                            && message.content == "Which option should I use?"
                    })
                    .count(),
                1
            );
            assert_eq!(
                parent
                    .messages
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|message| {
                        message.role == "assistant" && message.content == "ordinary answer"
                    })
                    .count(),
                1 + usize::from(parent.ordinary.is_some()),
                "recovery request must retain every prior candidate exactly once"
            );
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal cancel"}),
                        9,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let pending = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["id"] == 9 {
                        assert!(frame["error"].is_null(), "{frame}");
                        break serde_json::from_value::<SessionGoalResult>(frame["result"].clone())
                            .unwrap();
                    }
                    assert_eq!(frame["method"], "session/update", "{frame}");
                }
            })
            .await
            .expect("cancel must fence without waiting for the held parent");
            assert_eq!(
                pending.response,
                GoalResponse::TransitionPending(GoalPendingActionWire::Cancel,)
            );
            let fenced = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fenced.id, before.id);
            assert_eq!(fenced.status, zeroclaw_api::task::TaskStatus::Cancelled);
            assert_eq!(fenced.execution_epoch, resumed.execution_epoch + 1);
            turn.release.notify_one();
            let mut recovered_candidates = 0;
            let cancelled = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["method"] == "session/goal_update" {
                        let update: crate::rpc::types::SessionGoalUpdate =
                            serde_json::from_value(frame["params"].clone()).unwrap();
                        match update {
                            crate::rpc::types::SessionGoalUpdate::VerifiedCandidate {
                                session_id,
                                candidate,
                                ..
                            } => {
                                assert_eq!(session_id, SID);
                                assert_eq!(candidate, "ordinary answer");
                                assert_eq!(recovered_candidates, 0);
                                recovered_candidates += 1;
                            }
                            crate::rpc::types::SessionGoalUpdate::Lifecycle {
                                session_id,
                                response: GoalResponse::Cancelled(status),
                            } => {
                                assert_eq!(session_id, SID);
                                assert_eq!(recovered_candidates, 1);
                                break status;
                            }
                            other => {
                                panic!("cancelled recovery must not terminally fail: {other:?}")
                            }
                        }
                    } else {
                        assert_eq!(frame["method"], "session/update", "{frame}");
                    }
                }
            })
            .await
            .expect("cancelled recovery must settle the held operation and drain");
            assert_eq!(cancelled.task_id, before.id);
            assert_eq!(cancelled.status, GoalTaskStatusWire::Cancelled);
            assert_eq!(
                cancelled.accounting_state,
                GoalAccountingStateWire::Complete
            );
            crate::rpc::dispatch::connection_test_support::assert_held_goal_usage_attempts(
                tmp.path(),
                &before.id,
                2,
            )
            .await;
            let resumed_scope = zeroclaw_goal::GoalExecutionScope::new(
                before.id.clone(),
                key.clone(),
                resumed.execution_epoch,
            )
            .unwrap();
            assert!(!supervisor.owns_scope(&resumed_scope).await);
            let final_task = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(final_task.id, before.id);
            assert_eq!(final_task.status, zeroclaw_api::task::TaskStatus::Cancelled);
            assert_eq!(final_task.execution_epoch, resumed.execution_epoch + 1);
            let final_goal = registry.get_goal_task(&before.id).await.unwrap().unwrap();
            assert_eq!(final_goal.accounting_state, GoalAccountingState::Complete);
            assert!(
                final_goal.pending_call_id.is_none() && final_goal.pending_call_epoch.is_none()
            );
            let backend = Arc::clone(ctx.session_backend.as_ref().unwrap());
            let recovered_history =
                tokio::task::spawn_blocking(move || backend.load(&format!("rpc_{SID}")))
                    .await
                    .unwrap();
            let mut expected_history = history;
            expected_history.push(zeroclaw_api::model_provider::ChatMessage::assistant(
                "ordinary answer",
            ));
            assert_eq!(
                serde_json::to_value(recovered_history).unwrap(),
                serde_json::to_value(expected_history).unwrap()
            );
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 2);
            assert!(
                verifier_server
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if let Some(restarting) = restarting {
            tokio::time::timeout(Duration::from_secs(2), restarting)
                .await
                .expect("restart must drain the original parent")
                .unwrap()
                .unwrap();
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal status"}),
                        6,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        let paused = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                if restart && frame["id"] == 6 {
                    assert!(frame["error"].is_null(), "{frame}");
                    let result: SessionGoalResult =
                        serde_json::from_value(frame["result"].clone()).unwrap();
                    let GoalResponse::Status(status) = result.response else {
                        panic!("drained restart must have native paused status");
                    };
                    assert_eq!(events.reload_pause, Some(true));
                    assert_eq!(events.candidates, ["ordinary answer"]);
                    break status;
                }
                if let Some(status) = events.observe(&frame, SID) {
                    break status;
                }
            }
        })
        .await
        .expect("pause must settle after the actual parent turn");
        if fifo {
            tokio::time::timeout(Duration::from_secs(2), async {
                while events.applied_budget.is_none() {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert!(events.observe(&frame, SID).is_none());
                }
            })
            .await
            .expect("both queued controls must publish their final results");
            let budget = events.applied_budget.as_ref().unwrap();
            assert_eq!(budget.task_id, before.id);
            assert_eq!(budget.execution_epoch, before.execution_epoch);
            assert_eq!(budget.status, GoalTaskStatusWire::Running);
            assert_eq!(budget.accounting_state, GoalAccountingStateWire::Complete);
            assert_eq!(paused.token_limit, Some(7));
            crate::rpc::dispatch::connection_test_support::assert_budget_then_pause_intents(
                tmp.path(),
                &key,
                &before,
                "applied",
            )
            .await;
        }
        if supersession {
            tokio::time::timeout(Duration::from_secs(2), async {
                while !events.superseded_budget {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert!(events.observe(&frame, SID).is_none());
                }
            })
            .await
            .expect("superseded budget must have a visible final result");
            assert_eq!(paused.token_limit, Some(10));
            crate::rpc::dispatch::connection_test_support::assert_budget_intent_state(
                tmp.path(),
                &key,
                &before,
                "superseded",
            )
            .await;
        }
        assert_eq!(events.text, "ordinary answer");
        assert_eq!(
            paused.pause_reason,
            Some(if restart {
                GoalPauseReasonWire::DaemonRestart
            } else {
                GoalPauseReasonWire::OperatorPaused
            })
        );
        assert_eq!(paused.task_id, before.id);
        assert_eq!(paused.execution_epoch, before.execution_epoch + 1);
        assert_eq!(paused.accounting_state, GoalAccountingStateWire::Complete);
        assert!(paused.resumable);
        let goal = registry.get_goal_task(&before.id).await.unwrap().unwrap();
        assert_eq!(goal.accounting_state, GoalAccountingState::Complete);
        if supersession {
            assert_eq!(goal.effective_token_limit, Some(10));
        }
        if fifo {
            assert_eq!(goal.effective_token_limit, Some(7));
        }
        assert!(goal.pending_call_id.is_none());
        assert!(goal.pending_call_epoch.is_none());
        if let Some(verifier) = held_verifier {
            assert!(
                verifier
                    .turn
                    .completed
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert_eq!(
                verifier
                    .turn
                    .calls
                    .load(std::sync::atomic::Ordering::Acquire),
                1
            );
            crate::rpc::dispatch::connection_test_support::assert_pause_intent_state(
                tmp.path(),
                &key,
                &before,
                "applied",
            )
            .await;
            crate::rpc::dispatch::connection_test_support::assert_held_parent_and_verifier_usage(
                tmp.path(),
                &before.id,
            )
            .await;
            verifier.finish().await;
        } else {
            crate::rpc::dispatch::connection_test_support::assert_held_goal_usage(
                tmp.path(),
                &before.id,
            )
            .await;
        }
        assert!(turn.completed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
        if matches!(
            case,
            crate::rpc::dispatch::connection_test_support::GoalParentAdmissionCase::UnpricedResume
        ) {
            crate::rpc::dispatch::connection_test_support::assert_unpriced_goal_usage(
                tmp.path(),
                &before.id,
            )
            .await;
        }
        let backend = Arc::clone(ctx.session_backend.as_ref().unwrap());
        let history = tokio::task::spawn_blocking(move || backend.load(&format!("rpc_{SID}")))
            .await
            .unwrap();
        crate::rpc::dispatch::connection_test_support::assert_resume_history(&history, case);
        assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
        assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
        if let Some(verifier) = fifo_verifier_server {
            assert!(verifier.received_requests().await.unwrap().is_empty());
        }
        if restart {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal resume"}),
                        7,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["id"], 7);
            assert!(
                !frame["error"].is_null(),
                "retiring generation must reject resume: {frame}"
            );
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            let retained = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retained.id, before.id);
            assert_eq!(retained.status, zeroclaw_api::task::TaskStatus::Paused);
            assert_eq!(retained.execution_epoch, paused.execution_epoch);
            assert_eq!(
                registry.get_goal_task(&before.id).await.unwrap().unwrap(),
                goal
            );
            parent.restart.reopen_for_generation().await;
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            const ANSWER: &str = "Use option B.\nKeep the repair bounded.";
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({
                            "session_id": SID, "command": format!("/goal resume {ANSWER}")
                        }),
                        8,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (frame, resumed): (_, SessionGoalResult) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .expect("recovery notice must precede successor events");
            assert_eq!(frame["id"], 8);
            let GoalResponse::Resumed(resumed) = resumed.response else {
                panic!("explicit recovery must resume the same Goal");
            };
            assert_eq!(resumed.task_id, before.id);
            assert_eq!(resumed.execution_epoch, paused.execution_epoch + 1);
            assert_eq!(resumed.status, GoalTaskStatusWire::Running);
            tokio::time::timeout(Duration::from_secs(2), turn.started.notified())
                .await
                .expect("authorized recovery must admit the second parent");
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 2);
            parent.assert_restart_input(ANSWER);
            let supervisor = ctx.goal_runtime.supervisor(SID).await.unwrap();
            let resumed_scope = zeroclaw_goal::GoalExecutionScope::new(
                before.id.clone(),
                key.clone(),
                resumed.execution_epoch,
            )
            .unwrap();
            let mut recovery_events = GoalParentPauseEvents::new(case);
            recovery_events.announced = true;
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({
                            "session_id": SID, "command": "/goal pause now"
                        }),
                        9,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let pending: SessionGoalResult = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if frame["id"] == 9 {
                        assert!(frame["error"].is_null(), "{frame}");
                        break serde_json::from_value(frame["result"].clone()).unwrap();
                    }
                    assert!(recovery_events.observe(&frame, SID).is_none());
                }
            })
            .await
            .unwrap();
            assert_eq!(
                pending.response,
                GoalResponse::TransitionPending(GoalPendingActionWire::Pause)
            );
            let fenced = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fenced.status, zeroclaw_api::task::TaskStatus::Paused);
            assert_eq!(fenced.execution_epoch, resumed.execution_epoch + 1);
            turn.release.notify_one();
            let final_pause = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let frame = serde_json::from_str(&line).unwrap();
                    if let Some(status) = recovery_events.observe(&frame, SID) {
                        break status;
                    }
                }
            })
            .await
            .expect("recovered parent must settle and drain");
            assert_eq!(recovery_events.text, "ordinary answer");
            assert_eq!(final_pause.task_id, before.id);
            assert_eq!(final_pause.execution_epoch, resumed.execution_epoch + 1);
            assert_eq!(
                final_pause.pause_reason,
                Some(GoalPauseReasonWire::OperatorPaused)
            );
            assert_eq!(
                final_pause.accounting_state,
                GoalAccountingStateWire::Complete
            );
            assert!(final_pause.resumable);
            assert!(!supervisor.owns_scope(&resumed_scope).await);
            crate::rpc::dispatch::connection_test_support::assert_held_goal_usage_attempts(
                tmp.path(),
                &before.id,
                2,
            )
            .await;
            let backend = Arc::clone(ctx.session_backend.as_ref().unwrap());
            let recovered_history =
                tokio::task::spawn_blocking(move || backend.load(&format!("rpc_{SID}")))
                    .await
                    .unwrap();
            let mut expected_history = history;
            expected_history.push(zeroclaw_api::model_provider::ChatMessage::user(ANSWER));
            expected_history.push(zeroclaw_api::model_provider::ChatMessage::assistant(
                "ordinary answer",
            ));
            assert_eq!(
                serde_json::to_value(recovered_history).unwrap(),
                serde_json::to_value(expected_history).unwrap()
            );
            let settled = registry.get_goal_task(&before.id).await.unwrap().unwrap();
            assert_eq!(settled.accounting_state, GoalAccountingState::Complete);
            assert!(settled.pending_call_id.is_none() && settled.pending_call_epoch.is_none());
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 2);
            assert_eq!(ctx.sessions.get_generation(SID).await, Some(generation));
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
        }
        cancel.cancel();
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_deferred_settings_failure_reports_once_local_ipc() {
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal resume",
            crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion::SettingsFailure,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_deferred_explicit_budget_preserves_malformed_unused_defaults_local_ipc() {
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal budget set --tokens 100",
            crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion::ApplyBudgetWithInvalidUnusedDefault,
        ).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_launch_failure_reports_once_local_ipc() {
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal resume",
            crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion::LaunchFailure,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_deferred_audit_failure_reports_notice_once_local_ipc() {
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal resume",
            crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion::AuditFailure,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_deferred_audit_failure_competing_start_waits_for_notice_local_ipc() {
        exercise_goal_boundary_completion_over_local_ipc(
            "/goal resume",
            crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion::AuditFailureCompetingStart,
        )
        .await;
    }

    #[cfg(unix)]
    async fn exercise_goal_boundary_completion_over_local_ipc(
        command: &str,
        completion: crate::rpc::dispatch::connection_test_support::GoalBoundaryCompletion,
    ) {
        use crate::rpc::dispatch::connection_test_support::{
            GoalBoundaryCompletion, insert_held_session_with_owner,
            insert_immediate_session_with_owner, prepare_queued_goal_control_fixture,
        };
        use crate::rpc::types::SessionGoalResult;
        use crate::rpc::types::{GoalQueuedControlWire, GoalResponseWire as GoalResponse};
        use zeroclaw_goal::control::GoalSessionKey;

        const SID: &str = "goal-local-boundary";
        const OWNER: &str = "goal-local-owner";
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx(tmp.path());
        let replacing = matches!(completion, GoalBoundaryCompletion::Replace);
        let disposing = replacing || matches!(completion, GoalBoundaryCompletion::Dispose(_));
        if replacing {
            crate::rpc::dispatch::connection_test_support::prepare_goal_replacement_fixture(
                &mut ctx,
                tmp.path(),
            );
        }
        let (held_turn, goal_provider_probe) = if matches!(
            completion,
            GoalBoundaryCompletion::FinishOrdinaryTurn
                | GoalBoundaryCompletion::ApplyBudgetWithInvalidUnusedDefault
        ) {
            (
                Some(insert_held_session_with_owner(&ctx, tmp.path(), SID, OWNER).await),
                None,
            )
        } else if disposing {
            // No prompt is submitted in these cases. Any call means the
            // withdrawn control dispatched through the old session.
            (
                None,
                Some(insert_held_session_with_owner(&ctx, tmp.path(), SID, OWNER).await),
            )
        } else {
            insert_immediate_session_with_owner(&ctx, tmp.path(), SID, OWNER).await;
            (None, None)
        };
        let original_generation = ctx.sessions.get_generation(SID).await.unwrap();
        let competing_start = matches!(
            completion,
            GoalBoundaryCompletion::AuditFailureCompetingStart
        );
        let (registry, control, audit_gate) = if matches!(
            completion,
            GoalBoundaryCompletion::AuditFailure
                | GoalBoundaryCompletion::AuditFailureCompetingStart
        ) {
            let (registry, control, restart) =
                crate::rpc::dispatch::connection_test_support::prepare_queued_goal_control_fixture_with_restart(
                    &ctx, tmp.path(), SID, command,
                ).await;
            let gate = crate::rpc::dispatch::connection_test_support::gate_unlaunched_audit_failure_publication(
                &ctx, tmp.path(), SID, &registry, restart.as_ref(),
            ).await;
            (registry, control, Some(gate))
        } else {
            let (registry, control) =
                prepare_queued_goal_control_fixture(&ctx, tmp.path(), SID, command).await;
            (registry, control, None)
        };
        let key = GoalSessionKey::zero_code(SID).unwrap().durable_id();
        let disposition_store = ctx
            .goal_runtime
            .current_control_plane()
            .unwrap()
            .session_dispositions()
            .unwrap();
        let before = registry
            .current_goal_for_session(&key)
            .await
            .unwrap()
            .unwrap();
        let mut ordinary = if held_turn.is_some() {
            None
        } else {
            Some(ctx.sessions.session_queue.acquire(SID).await.unwrap())
        };
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_context = Arc::clone(&ctx);
        let server_cancel = cancel.clone();
        let server = zeroclaw_spawn::spawn!(run_local_listener(
            server_context,
            server_cancel,
            test_client_count(),
            None,
        ));
        wait_for_socket(&sock_path).await;
        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(reader);
        let init = InitializeParams {
            protocol_version: 1,
            tui_id: Some(OWNER.into()),
            tui_sig: None,
            env: Default::default(),
            client_capabilities: Some(serde_json::json!({ "goalStreamOwnership": {} })),
            auth_token: None,
            auth_provider: None,
        };
        writer
            .write_all(rpc_request(Method::Initialize, &init, 1).as_bytes())
            .await
            .unwrap();
        let (_, _): (_, serde_json::Value) = read_result(&mut reader).await;
        if let Some(turn) = &held_turn {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionPrompt,
                        &serde_json::json!({"session_id": SID, "prompt": "ordinary work"}),
                        4,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), turn.started.notified())
                .await
                .expect("the ordinary prompt must reach its real model call");
        }
        writer
            .write_all(
                rpc_request(
                    Method::SessionGoal,
                    &serde_json::json!({
                        "session_id": SID, "command": command,
                    }),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let (_, response): (_, SessionGoalResult) =
            tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                .await
                .expect("the control acknowledgement must not wait for an ordinary turn");
        assert_eq!(response.response, GoalResponse::Queued(control));
        if let Some(turn) = &held_turn {
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
            assert!(!turn.exited.load(std::sync::atomic::Ordering::Acquire));
            assert!(!turn.completed.load(std::sync::atomic::Ordering::Acquire));
            assert!(ctx.sessions.has_inflight_turn(SID));
        }
        let task = registry
            .current_goal_for_session(&key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(&task).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "queued controls must leave their canonical predecessor unchanged"
        );
        if control == GoalQueuedControlWire::Budget {
            crate::rpc::dispatch::connection_test_support::assert_budget_intent_state(
                tmp.path(),
                &key,
                &before,
                "pending",
            )
            .await;
        }
        assert_eq!(
            registry
                .get_goal_task(&task.id)
                .await
                .unwrap()
                .unwrap()
                .effective_token_limit,
            Some(10)
        );
        if matches!(completion, GoalBoundaryCompletion::Shutdown) {
            tokio::time::timeout(Duration::from_secs(2), async {
                while ctx.sessions.session_queue.queue_depth(SID).await != 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the queued continuation must own a session reservation");
            cancel.cancel();
            tokio::time::timeout(
                crate::rpc::CONNECTION_DRAIN_GRACE + Duration::from_secs(2),
                server,
            )
            .await
            .expect("listener shutdown must not wait for the held ordinary turn")
            .unwrap()
            .unwrap();
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 1);
            crate::rpc::dispatch::connection_test_support::assert_goal_control_abandoned_on_shutdown(
                tmp.path(), &key,
            ).await;
            assert!(ctx.sessions.get_generation(SID).await.is_some());
            let after = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert_eq!(
                registry
                    .get_goal_task(&task.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .effective_token_limit,
                Some(10)
            );
            drop(ordinary.take());
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
            return;
        }
        if matches!(
            completion,
            GoalBoundaryCompletion::SettingsFailure
                | GoalBoundaryCompletion::ApplyBudgetWithInvalidUnusedDefault
        ) {
            let mut config = ctx.config.snapshot();
            config.goal.default_cost_limit_usd = Some(-1.0);
            ctx.config_authority.publish_for_test(config);
        }
        let private_config_before = matches!(
            completion,
            GoalBoundaryCompletion::ApplyBudgetWithInvalidUnusedDefault
        )
        .then(|| serde_json::to_value(ctx.config.snapshot()).unwrap());
        if matches!(completion, GoalBoundaryCompletion::LaunchFailure) {
            ctx.goal_runtime
                .fail_test_launch_bind(key.clone(), before.execution_epoch + 1);
        }
        if matches!(
            completion,
            GoalBoundaryCompletion::AuditFailure
                | GoalBoundaryCompletion::AuditFailureCompetingStart
        ) {
            let database = tmp.path().join("control_plane.db");
            tokio::task::spawn_blocking(move || {
                // Refuse only the settlement after the admitted resume commits.
                rusqlite::Connection::open(database)
                    .unwrap()
                    .execute_batch(
                        "CREATE TRIGGER fixture_refuse_goal_audit
                     BEFORE UPDATE OF state ON goal_control_intents
                     WHEN NEW.state = 'applied'
                     BEGIN SELECT RAISE(ABORT, 'private fixture audit detail'); END;",
                    )
                    .unwrap();
            })
            .await
            .unwrap();
        }
        let replacing = matches!(completion, GoalBoundaryCompletion::Replace);
        let disposing = replacing || matches!(completion, GoalBoundaryCompletion::Dispose(_));
        if let GoalBoundaryCompletion::Dispose(method) = completion {
            writer
                .write_all(
                    rpc_request(method, &serde_json::json!({"session_id": SID}), 3).as_bytes(),
                )
                .await
                .unwrap();
        } else if replacing {
            writer
                .write_all(
                    rpc_request(
                        Method::SessionNew,
                        &serde_json::json!({
                            "agent_alias": "test-agent", "session_id": SID,
                            "chat_mode": "acp", "cwd": tmp.path(), "keep_siblings": true,
                        }),
                        3,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        } else {
            drop(ordinary.take());
            if let Some(turn) = &held_turn {
                turn.release.notify_one();
            }
        }
        if let Some(gate) = &audit_gate {
            crate::rpc::dispatch::connection_test_support::await_unlaunched_failure_publication(
                gate,
                tmp.path(),
            )
            .await;
            if competing_start {
                writer.write_all(rpc_request(Method::SessionGoal,
                &serde_json::json!({"session_id": SID, "command": "/goal start --tokens 100 competing fixture objective"}), 6,
            ).as_bytes()).await.unwrap();
                let acknowledgement = tokio::time::timeout(
                    Duration::from_secs(2),
                    read_result::<SessionGoalResult>(&mut reader),
                )
                .await
                .expect("competing Start must be acknowledged before the failure notice");
                assert_eq!(acknowledgement.0["id"], 6);
                assert_eq!(
                    acknowledgement.1.response,
                    GoalResponse::Queued(GoalQueuedControlWire::Start)
                );
                crate::rpc::dispatch::connection_test_support::assert_goal_launch_failure_state(
                    &ctx,
                    registry.as_ref(),
                    &key,
                    &before,
                    SID,
                    original_generation,
                )
                .await;
            }
            crate::rpc::dispatch::connection_test_support::release_unlaunched_failure_publication(
                gate,
            );
        }
        let mut ordinary_text = String::new();
        let mut ordinary_response_seen = false;
        let mut ordinary_completed = false;
        let frame = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                if held_turn.is_none() || frame["method"] == "session/goal_update" {
                    break frame;
                }
                if frame["id"] == 4 {
                    crate::rpc::dispatch::connection_test_support::assert_ordinary_prompt_acknowledgement(
                        &frame, SID,
                    );
                    ordinary_response_seen = true;
                } else {
                    ordinary_completed |= crate::rpc::dispatch::connection_test_support::observe_ordinary_turn_update(
                        &frame, SID, &mut ordinary_text,
                    );
                }
            }
        })
        .await
        .expect("the control must settle after the ordinary model turn");
        if let Some(turn) = &held_turn {
            assert_eq!(ordinary_text, "ordinary answer");
            assert!(
                ordinary_completed,
                "ordinary completion must precede the Goal notice"
            );
            assert!(turn.completed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(turn.calls.load(std::sync::atomic::Ordering::Acquire), 1);
        }
        assert_eq!(frame["method"], "session/goal_update");
        let update: crate::rpc::types::SessionGoalUpdate =
            serde_json::from_value(frame["params"].clone()).unwrap();
        if competing_start {
            crate::rpc::dispatch::connection_test_support::assert_goal_launch_failure_frame(
                &frame, SID,
            );
            assert!(!frame.to_string().contains("private fixture audit detail"));
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let started: serde_json::Value = serde_json::from_str(&line).unwrap();
            let started_update: crate::rpc::types::SessionGoalUpdate =
                serde_json::from_value(started["params"].clone()).unwrap();
            assert!(
                matches!(started_update, crate::rpc::types::SessionGoalUpdate::Lifecycle {
                session_id, response: GoalResponse::Started(_)
            } if session_id == SID),
                "failure notice must precede Started without command_failed: {started}"
            );
            let successor = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(
                successor.id, before.id,
                "the queued Start must replace the notified predecessor"
            );
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal cancel"}),
                        7,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    let next: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert!(next["params"]["command_failed"].is_null(), "{next}");
                    assert!(!next.to_string().contains("private fixture audit detail"));
                    if next["id"] == 7 {
                        assert!(next["error"].is_null(), "{next}");
                        break;
                    }
                }
            })
            .await
            .expect("competing Goal must accept immediate cancellation");
            assert_eq!(
                ctx.sessions.get_generation(SID).await,
                Some(original_generation)
            );
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if matches!(completion, GoalBoundaryCompletion::AuditFailure) {
            crate::rpc::dispatch::connection_test_support::assert_goal_launch_failure(
                &ctx,
                registry.as_ref(),
                &key,
                &before,
                SID,
                original_generation,
                &frame,
            )
            .await;
            assert!(!frame.to_string().contains("private fixture audit detail"));
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal status"}),
                        5,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let next: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(next["id"], 5, "no duplicate command failure: {next}");
            assert!(next["error"].is_null(), "{next}");
            crate::rpc::dispatch::connection_test_support::assert_goal_control_applied(
                tmp.path(),
                &key,
            )
            .await;
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if matches!(completion, GoalBoundaryCompletion::LaunchFailure) {
            assert!(matches!(update,
                crate::rpc::types::SessionGoalUpdate::Lifecycle {
                    session_id, response: GoalResponse::Resumed(_)
                } if session_id == SID));
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let failed: serde_json::Value = serde_json::from_str(&line).unwrap();
            crate::rpc::dispatch::connection_test_support::assert_goal_launch_failure(
                &ctx,
                registry.as_ref(),
                &key,
                &before,
                SID,
                original_generation,
                &failed,
            )
            .await;
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal status"}),
                        5,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            line.clear();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let next: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(next["id"], 5, "no duplicate command failure: {next}");
            assert!(next["error"].is_null(), "{next}");
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if matches!(completion, GoalBoundaryCompletion::SettingsFailure) {
            assert!(
                matches!(update, crate::rpc::types::SessionGoalUpdate::CommandFailed { session_id } if session_id == SID)
            );
            assert_eq!(
                frame["params"],
                serde_json::json!({"command_failed": {"session_id": SID}})
            );
            crate::rpc::dispatch::connection_test_support::assert_goal_control_dropped(
                tmp.path(),
                &key,
            )
            .await;
            assert_eq!(
                serde_json::to_value(
                    registry
                        .current_goal_for_session(&key)
                        .await
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert_eq!(
                registry
                    .get_goal_task(&task.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .effective_token_limit,
                Some(10)
            );
            assert_eq!(
                ctx.sessions.get_generation(SID).await,
                Some(original_generation)
            );
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
            // The fault has settled; restore valid settings for the read-only
            // response barrier that detects any duplicate final notification.
            let mut config = ctx.config.snapshot();
            config.goal.default_cost_limit_usd = Some(0.0);
            ctx.config_authority.publish_for_test(config);
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id": SID, "command": "/goal status"}),
                        5,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let next: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                next["id"], 5,
                "no duplicate final may precede the status response: {next}"
            );
            assert!(next["error"].is_null(), "{next}");
            cancel.cancel();
            drop(writer);
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        let crate::rpc::types::SessionGoalUpdate::Lifecycle {
            session_id,
            response,
        } = update
        else {
            panic!("expected the final control lifecycle response");
        };
        assert_eq!(session_id, SID);
        if disposing {
            match response {
                GoalResponse::AlreadyPaused(status) | GoalResponse::Terminal(status) => {
                    assert_eq!(status.task_id, before.id);
                    assert_eq!(status.execution_epoch, before.execution_epoch);
                    assert_eq!(status.token_limit, Some(10));
                }
                GoalResponse::Stale => {}
                other => panic!("closed control must not apply its transition: {other:?}"),
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let original = ctx.sessions.goal_session_snapshot(SID).await.unwrap();
                    assert_eq!(original.generation, original_generation);
                    if original.goal_admission_is_fenced()
                        && ctx.sessions.session_queue.queue_depth(SID).await == 2
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the original generation must be fenced while removal waits for the actor");
            let retained = registry
                .current_goal_for_session(&key)
                .await
                .unwrap()
                .expect("control closure cannot remove the Goal before session commit");
            assert_eq!(
                serde_json::to_value(&retained).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert_eq!(
                registry
                    .get_goal_task(&before.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .effective_token_limit,
                Some(10),
            );
            drop(ordinary.take());
            let (frame, result): (_, serde_json::Value) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .expect("session removal must finish after the ordinary permit releases");
            assert_eq!(frame["id"], serde_json::json!(3));
            assert_eq!(result["session_id"], SID);
            assert!(
                registry
                    .current_goal_for_session(&key)
                    .await
                    .unwrap()
                    .is_none(),
                "the successful session commit must clear the retired Goal binding"
            );
            assert!(registry.get_goal_task(&before.id).await.unwrap().is_none());
            assert_eq!(
                goal_provider_probe
                    .as_ref()
                    .unwrap()
                    .calls
                    .load(std::sync::atomic::Ordering::Acquire),
                0,
                "the withdrawn control must not dispatch a successor"
            );
            if replacing {
                assert_ne!(
                    ctx.sessions.get_generation(SID).await,
                    Some(original_generation)
                );
                assert_eq!(
                    ctx.sessions.chat_mode(SID).await,
                    Some(crate::rpc::types::ChatMode::Acp)
                );
            } else {
                let effect = match completion {
                    GoalBoundaryCompletion::Dispose(Method::SessionClose) => "closed",
                    GoalBoundaryCompletion::Dispose(Method::SessionDelete) => "deleted",
                    GoalBoundaryCompletion::Dispose(Method::SessionKill) => "killed",
                    _ => unreachable!("only native removal operations reach this branch"),
                };
                assert_eq!(result[effect], true, "{result}");
                assert!(ctx.sessions.get_generation(SID).await.is_none());
                assert!(
                    disposition_store
                        .session_disposition(&key)
                        .unwrap()
                        .is_none(),
                    "successful session deletion must clear its disposition row"
                );
            }
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
        } else {
            let GoalResponse::BudgetUpdated(status) = response else {
                panic!("expected the committed budget lifecycle response");
            };
            assert_eq!(status.token_limit, Some(100));
            if private_config_before.is_some() {
                assert_eq!(status.task_id, before.id);
                assert_eq!(status.execution_epoch, before.execution_epoch);
                assert_eq!(
                    serde_json::to_value(
                        registry
                            .current_goal_for_session(&key)
                            .await
                            .unwrap()
                            .unwrap()
                    )
                    .unwrap(),
                    serde_json::to_value(&before).unwrap(),
                    "explicit budget edit preserves the exact durable owner"
                );
            }
            crate::rpc::dispatch::connection_test_support::assert_budget_intent_state(
                tmp.path(),
                &key,
                &before,
                "applied",
            )
            .await;
            assert_eq!(
                registry
                    .get_goal_task(&task.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .effective_token_limit,
                Some(100)
            );
        }
        if held_turn.is_some() && !ordinary_response_seen {
            let (frame, _): (_, serde_json::Value) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .expect("the ordinary prompt must finish without cancellation");
            assert_eq!(frame["id"], 4);
            crate::rpc::dispatch::connection_test_support::assert_ordinary_prompt_acknowledgement(
                &frame, SID,
            );
        }
        if held_turn.is_some() {
            assert!(!ctx.sessions.has_inflight_turn(SID));
            assert_eq!(
                ctx.sessions.get_generation(SID).await,
                Some(original_generation)
            );
            assert_eq!(ctx.sessions.session_queue.queue_depth(SID).await, 0);
        }
        if let Some(private_config) = private_config_before {
            assert_eq!(
                serde_json::to_value(ctx.config.snapshot()).unwrap(),
                private_config,
                "successful explicit budget edit leaves malformed unused defaults untouched"
            );
            writer
                .write_all(
                    rpc_request(
                        Method::SessionGoal,
                        &serde_json::json!({"session_id":SID,"command":"/goal status"}),
                        5,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let (frame, status): (_, SessionGoalResult) =
                tokio::time::timeout(Duration::from_secs(2), read_result(&mut reader))
                    .await
                    .unwrap();
            assert_eq!(
                frame["id"], 5,
                "no error or duplicate lifecycle frame before the status barrier"
            );
            assert!(
                matches!(status.response,GoalResponse::Status(status) if status.task_id == before.id && status.token_limit == Some(100))
            );
        }
        cancel.cancel();
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_objective_controls_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::goal_objective_controls_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::ObjectiveControls,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_preserves_question_and_multiline_resume_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_preserves_question_and_multiline_resume_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::Answered,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_recall_question_answer_and_continuation_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_recall_question_answer_and_continuation_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::RecallAnswered,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_recall_none_control_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_recall_none_control_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::RecallNoneControl,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_switch_control_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::ordinary_switch_control_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::OrdinarySwitchControl,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_fallback_control_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::ordinary_fallback_control_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::OrdinaryFallbackControl,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_routing_control_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_routing_control_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::RoutingControl,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_receipts_are_presentation_only_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_receipts_are_presentation_only_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::Receipts,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_fallback_receipts_are_presentation_only_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_fallback_receipts_are_presentation_only_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::FallbackReceipts,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_switch_receipts_are_presentation_only_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_switch_receipts_are_presentation_only_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::SwitchReceipts,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_preserves_answer_equal_to_objective_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_preserves_answer_equal_to_objective_over_local_ipc",
            crate::rpc::goal_transport_test_support::ANSWER,
            crate::rpc::goal_transport_test_support::ResumeScenario::Answered,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_preserves_plain_resume_without_answer_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_preserves_plain_resume_without_answer_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::PlainThenAnswered,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_preserves_user_prefix_equal_to_objective_over_local_ipc() {
        active_goal_local_fixture(
            "rpc::local::tests::active_goal_preserves_user_prefix_equal_to_objective_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::PrefixMatchesObjective,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_with_local_capability_completes_over_local_ipc() {
        goal_local_fixture(
            "rpc::local::tests::active_goal_with_local_capability_completes_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::Answered,
            true,
        )
        .await;
    }

    #[cfg(unix)]
    async fn active_goal_local_fixture(
        test_name: &str,
        objective: &str,
        scenario: crate::rpc::goal_transport_test_support::ResumeScenario,
    ) {
        goal_local_fixture(test_name, objective, scenario, false).await;
    }

    #[cfg(unix)]
    async fn goal_local_fixture(
        test_name: &str,
        objective: &str,
        scenario: crate::rpc::goal_transport_test_support::ResumeScenario,
        with_local_capability: bool,
    ) {
        goal_local_fault_fixture(test_name, objective, scenario, with_local_capability, None).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_answer_append_failure_precedes_notice_over_local_ipc() {
        goal_local_fault_fixture(
            "rpc::local::tests::goal_answer_append_failure_precedes_notice_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::Answered,
            false,
            Some(crate::rpc::goal_transport_test_support::GoalTransportFailure::AnswerAppend),
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_prefix_projection_failure_precedes_notice_over_local_ipc() {
        goal_local_fault_fixture(
            "rpc::local::tests::goal_prefix_projection_failure_precedes_notice_over_local_ipc",
            crate::rpc::goal_transport_test_support::OBJECTIVE,
            crate::rpc::goal_transport_test_support::ResumeScenario::Answered,
            false,
            Some(crate::rpc::goal_transport_test_support::GoalTransportFailure::PrefixProjection),
        )
        .await;
    }

    #[cfg(unix)]
    async fn goal_local_fault_fixture(
        test_name: &str,
        objective: &str,
        scenario: crate::rpc::goal_transport_test_support::ResumeScenario,
        with_local_capability: bool,
        failure: Option<crate::rpc::goal_transport_test_support::GoalTransportFailure>,
    ) {
        use crate::rpc::goal_transport_test_support::{
            ActiveGoalFixture, GoalTestTransport, assert_active_goal_scenario_with_objective,
            run_isolated,
        };

        if run_isolated(test_name).await {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let fixture = match failure {
            Some(crate::rpc::goal_transport_test_support::GoalTransportFailure::AnswerAppend) => {
                ActiveGoalFixture::with_answer_append_failure(tmp.path()).await
            }
            Some(
                crate::rpc::goal_transport_test_support::GoalTransportFailure::PrefixProjection,
            ) => ActiveGoalFixture::with_prefix_projection_failure(tmp.path()).await,
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::ObjectiveControls =>
            {
                ActiveGoalFixture::with_objective_edit(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::RecallAnswered =>
            {
                ActiveGoalFixture::with_recall(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::Diagnostics =>
            {
                ActiveGoalFixture::with_diagnostics(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::LocalStop =>
            {
                ActiveGoalFixture::with_local_stop(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::AskUser =>
            {
                ActiveGoalFixture::with_ask_user(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::RecallNoneControl =>
            {
                ActiveGoalFixture::with_recall_none_control(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::Receipts =>
            {
                ActiveGoalFixture::with_receipts(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::FallbackReceipts
                || scenario == crate::rpc::goal_transport_test_support::ResumeScenario::OrdinaryFallbackControl =>
            {
                ActiveGoalFixture::with_fallback_receipts(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::SwitchReceipts
                || scenario == crate::rpc::goal_transport_test_support::ResumeScenario::OrdinarySwitchControl =>
            {
                ActiveGoalFixture::with_switch_receipts(tmp.path()).await
            }
            None if scenario
                == crate::rpc::goal_transport_test_support::ResumeScenario::RoutingControl =>
            {
                ActiveGoalFixture::with_routing_control(tmp.path()).await
            }
            None => ActiveGoalFixture::new(tmp.path()).await,
        };
        if with_local_capability {
            fixture.add_local_capability().await;
        }
        let sock_path = tmp.path().join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let ctx = Arc::clone(&fixture.context);
        let server = zeroclaw_spawn::spawn!(async move {
            run_local_listener(ctx, server_cancel, test_client_count(), None).await
        });
        wait_for_socket(&sock_path).await;
        let socket = tokio::net::UnixStream::connect(sock_path).await.unwrap();
        let (reader, writer) = socket.into_split();
        let mut transport = GoalTestTransport::Local(tokio::io::BufReader::new(reader), writer);
        match failure {
            Some(crate::rpc::goal_transport_test_support::GoalTransportFailure::AnswerAppend) => {
                crate::rpc::goal_transport_test_support::assert_answer_append_failure(
                    &fixture,
                    &mut transport,
                    false,
                )
                .await;
            }
            Some(
                crate::rpc::goal_transport_test_support::GoalTransportFailure::PrefixProjection,
            ) => {
                crate::rpc::goal_transport_test_support::assert_prefix_projection_failure(
                    &fixture,
                    &mut transport,
                    false,
                )
                .await;
            }
            None => {
                assert_active_goal_scenario_with_objective(
                    &fixture,
                    &mut transport,
                    false,
                    objective,
                    scenario,
                )
                .await;
            }
        }
        if with_local_capability {
            let agent = fixture
                .context
                .sessions
                .get_agent(crate::rpc::goal_transport_test_support::SESSION_ID)
                .await
                .unwrap();
            assert!(
                agent
                    .lock()
                    .await
                    .channel_handles()
                    .reaction
                    .read()
                    .contains_key("git.main")
            );
        }
        drop(transport);
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(8), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn goal_resume_surfaces_late_grant_refusal_without_persisting_answer_over_local_ipc() {
        use crate::rpc::goal_transport_test_support::{
            ActiveGoalFixture, GoalTestTransport, assert_admitted_goal_grant_refusal, run_isolated,
        };
        if run_isolated(
            "rpc::local::tests::goal_resume_surfaces_late_grant_refusal_without_persisting_answer_over_local_ipc",
        )
        .await
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: geteuid is a parameter-free query of this test process.
        let uid = unsafe { libc::geteuid() };
        let fixture = ActiveGoalFixture::with_local_execute_grant(tmp.path(), uid).await;
        let sock_path = tmp.path().join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let ctx = Arc::clone(&fixture.context);
        let server = zeroclaw_spawn::spawn!(async move {
            run_local_listener(ctx, server_cancel, test_client_count(), None).await
        });
        wait_for_socket(&sock_path).await;
        let (reader, writer) = tokio::net::UnixStream::connect(sock_path)
            .await
            .unwrap()
            .into_split();
        let mut transport = GoalTestTransport::Local(tokio::io::BufReader::new(reader), writer);
        assert_admitted_goal_grant_refusal(&fixture, &mut transport).await;
        drop(transport);
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(8), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_local_explains_an_overlong_socket_path() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("d".repeat(platform::MAX_SOCKET_PATH_BYTES));
        let config = Config {
            data_dir,
            ..Config::default()
        };

        let error = call_local(&config, "agents/list", serde_json::json!({}))
            .await
            .expect_err("an over-long socket path cannot connect");
        let LocalRpcCallError::Unavailable { source, .. } = &error else {
            panic!("expected Unavailable, got {error:?}");
        };
        assert_eq!(source.kind(), ErrorKind::InvalidInput);
        let message = error.to_string();
        assert!(
            message.contains(&format!(
                "this platform allows at most {}",
                platform::MAX_SOCKET_PATH_BYTES
            )),
            "{message}"
        );
        assert!(message.contains("ZEROCLAW_SOCKET"), "{message}");
        assert!(message.contains("--config-dir"), "{message}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_rejects_before_initialize() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, test_client_count(), None).await;
        });

        wait_for_socket(&sock_path).await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(reader);

        writer
            .write_all(rpc_request(Method::Status, &serde_json::json!({}), 1).as_bytes())
            .await
            .unwrap();

        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let resp: serde_json::Value = serde_json::from_str(line.trim()).unwrap();

        assert!(resp["error"].is_object());
        assert_eq!(
            resp["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::AUTH_REQUIRED
        );

        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(false);
        let readiness = crate::daemon::SocketReadinessReporter::new(move || {
            let _ = ready_tx.send(true);
        });

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(
                server_ctx,
                server_cancel,
                test_client_count(),
                Some(readiness),
            )
            .await;
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            ready_rx.wait_for(|ready| *ready).await.unwrap();
        })
        .await
        .expect("local IPC should report its secured bind");

        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(&sock_path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "socket should be owner-only (0o600), got {mode:#o}"
        );

        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_socket_is_not_stolen_by_second_listener() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let first = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });

        wait_for_socket(&sock_path).await;

        let second = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_local_listener(
                ctx.clone(),
                CancellationToken::new(),
                test_client_count(),
                None,
            ),
        )
        .await
        .expect("the incumbent probe should complete")
        .expect_err("a second listener must not replace a live endpoint");
        assert_eq!(
            second
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::AddrInUse)
        );
        assert!(
            tokio::net::UnixStream::connect(&sock_path).await.is_ok(),
            "the incumbent listener should remain reachable"
        );

        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .expect("the incumbent listener should stop after cancellation")
            .unwrap()
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_stale_start_is_serialized_before_cleanup() {
        // A concurrently spawned child can inherit the temporary listener
        // before this test drops it, making the stale endpoint appear live.
        // Run the real body in a dedicated child so no other test can retain
        // that descriptor during the stale-cleanup assertion.
        if std::env::var_os(CONCURRENT_STALE_START_TEST_CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("resolve current test binary");
            let status = tokio::process::Command::new(exe)
                .arg("rpc::local::tests::concurrent_stale_start_is_serialized_before_cleanup")
                .arg("--exact")
                .arg("--test-threads=1")
                .env(CONCURRENT_STALE_START_TEST_CHILD_ENV, "1")
                .status()
                .await
                .expect(
                    "relaunch concurrent_stale_start_is_serialized_before_cleanup in isolation",
                );
            assert!(
                status.success(),
                "isolated concurrent_stale_start_is_serialized_before_cleanup failed: {status}"
            );
            return;
        }

        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("daemon.sock");
        let stale_listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        drop(stale_listener);
        wait_for_stale_socket(&sock_path).await;

        let stale_metadata = std::fs::symlink_metadata(&sock_path).unwrap();
        let stale_identity = (stale_metadata.dev(), stale_metadata.ino());

        // Pause the first startup immediately after it owns cleanup authority.
        // A concurrent startup must fail before it can inspect or unlink the
        // stale endpoint, then the lock owner can complete the bind.
        let first_lock = platform::EndpointLock::acquire(&sock_path).unwrap();
        let contender = match platform::bind(&sock_path).await {
            Ok(_) => panic!("a concurrent startup must not enter stale cleanup"),
            Err(error) => error,
        };
        assert_eq!(
            contender
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::AddrInUse)
        );

        let current_metadata = std::fs::symlink_metadata(&sock_path).unwrap();
        assert_eq!(
            (current_metadata.dev(), current_metadata.ino()),
            stale_identity,
            "the losing startup must not mutate the stale endpoint"
        );

        let (listener, guard) = platform::bind_locked(&sock_path, first_lock).await.unwrap();
        assert!(tokio::net::UnixStream::connect(&sock_path).await.is_ok());

        drop(listener);
        drop(guard);
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_length_check_matches_the_platform_bind_limit() {
        use std::os::unix::net::SocketAddr;

        let longest = PathBuf::from(format!(
            "/{}",
            "s".repeat(platform::MAX_SOCKET_PATH_BYTES - 1)
        ));
        assert_eq!(longest.as_os_str().len(), platform::MAX_SOCKET_PATH_BYTES);
        platform::require_bindable_path(&longest).expect("a path at the limit must pass");
        SocketAddr::from_pathname(&longest).expect("std must accept a path at the limit");

        let over = PathBuf::from(format!("/{}", "s".repeat(platform::MAX_SOCKET_PATH_BYTES)));
        let over_len = over.as_os_str().len();
        let error = platform::require_bindable_path(&over)
            .expect_err("a path one byte over the limit must be rejected");
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::InvalidInput)
        );
        let message = format!("{error:#}");
        assert!(message.contains(&format!("{over_len} bytes")), "{message}");
        assert!(message.contains(&over.display().to_string()), "{message}");
        assert!(message.contains("ZEROCLAW_SOCKET"), "{message}");
        assert!(message.contains("--config-dir"), "{message}");
        assert_eq!(
            SocketAddr::from_pathname(&over)
                .map(|_| ())
                .map_err(|error| error.kind()),
            Err(ErrorKind::InvalidInput),
            "std must reject the same path, so the check is no stricter than bind(2)"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_rejects_an_overlong_socket_path_before_creating_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let base_len = tmp.path().as_os_str().len() + 1;
        let padding = (platform::MAX_SOCKET_PATH_BYTES + 1)
            .saturating_sub(base_len)
            .max(1);
        let sock_path = tmp.path().join("s".repeat(padding));

        let error = match platform::bind(&sock_path).await {
            Ok(_) => panic!("an overlong socket path must not bind"),
            Err(error) => error,
        };
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::InvalidInput)
        );
        assert!(format!("{error:#}").contains("ZEROCLAW_SOCKET"));

        let mut lock_name = sock_path.as_os_str().to_os_string();
        lock_name.push(".lock");
        assert!(
            !PathBuf::from(lock_name).exists(),
            "a rejected path must not leave a lifecycle lock behind"
        );
        assert!(!sock_path.exists());
    }

    #[cfg(unix)]
    async fn wait_for_stale_socket(path: &std::path::Path) {
        let started = tokio::time::Instant::now();
        let timeout = Duration::from_secs(2);

        loop {
            match tokio::net::UnixStream::connect(path).await {
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => return,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    panic!("synthetic stale endpoint disappeared before cleanup test: {error}");
                }
                Err(error) if started.elapsed() >= timeout => {
                    panic!("synthetic stale endpoint did not settle before cleanup test: {error}");
                }
                Ok(_) if started.elapsed() >= timeout => {
                    panic!("synthetic stale endpoint stayed reachable before cleanup test");
                }
                Ok(_) | Err(_) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }

    /// Set on the re-executed child so `endpoint_lock_is_held_through_guard_cleanup`
    /// runs its real assertions instead of relaunching itself again.
    #[cfg(unix)]
    const ENDPOINT_LOCK_TEST_CHILD_ENV: &str = "ZEROCLAW_ENDPOINT_LOCK_TEST_CHILD";

    /// Set on the re-executed child so
    /// `concurrent_stale_start_is_serialized_before_cleanup` runs its real
    /// assertions instead of relaunching itself again.
    #[cfg(unix)]
    const CONCURRENT_STALE_START_TEST_CHILD_ENV: &str =
        "ZEROCLAW_CONCURRENT_STALE_START_TEST_CHILD";

    #[cfg(unix)]
    #[tokio::test]
    async fn endpoint_lock_is_held_through_guard_cleanup() {
        // This test drops a real EndpointLock and then requires that a
        // fresh acquire of the same path immediately succeeds. `flock()`,
        // which EndpointLock uses, is scoped to the *open file
        // description*, and `fork()` duplicates a process's whole
        // descriptor table into any child it creates. If some unrelated
        // test elsewhere in this binary forks a subprocess (the shell
        // tool, a sandbox backend, ...) at the exact instant our lock's
        // descriptor happens to be open, that child inherits a reference
        // that keeps the lock alive past our own `drop()`, and the
        // reacquire below spuriously observes it as still owned. This is
        // not about path uniqueness — this test's `tempfile::tempdir()`
        // path is already unique — it is about the whole test binary
        // process's descriptor table being shared with every other
        // concurrently running test.
        //
        // The only way to make the reacquire deterministic is to guarantee
        // nothing else can fork while it happens, so the real body below
        // runs in a freshly exec'd child process dedicated to this one
        // test, whose descriptor table nothing else can share.
        if std::env::var_os(ENDPOINT_LOCK_TEST_CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("resolve current test binary");
            let status = tokio::process::Command::new(exe)
                .arg("rpc::local::tests::endpoint_lock_is_held_through_guard_cleanup")
                .arg("--exact")
                .arg("--test-threads=1")
                .env(ENDPOINT_LOCK_TEST_CHILD_ENV, "1")
                .status()
                .await
                .expect("relaunch endpoint_lock_is_held_through_guard_cleanup in isolation");
            assert!(
                status.success(),
                "isolated endpoint_lock_is_held_through_guard_cleanup failed: {status}"
            );
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("daemon.sock");
        let (listener, guard) = platform::bind(&sock_path).await.unwrap();

        std::fs::remove_file(&sock_path).unwrap();
        let replacement = tokio::net::UnixListener::bind(&sock_path).unwrap();

        let contender = match platform::EndpointLock::acquire(&sock_path) {
            Ok(_) => panic!("the endpoint lock must remain held until guard cleanup finishes"),
            Err(error) => error,
        };
        assert_eq!(
            contender
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::AddrInUse)
        );

        drop(listener);
        drop(guard);

        assert!(
            tokio::net::UnixStream::connect(&sock_path).await.is_ok(),
            "guard cleanup must preserve a replacement endpoint"
        );
        let _next_owner = platform::EndpointLock::acquire(&sock_path).unwrap();
        drop(replacement);
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_lock_rejects_symlinked_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("daemon.sock");
        let target = tmp.path().join("elsewhere");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, tmp.path().join("daemon.sock.lock")).unwrap();

        platform::EndpointLock::acquire(&sock_path)
            .expect_err("a symlinked lock entry must not be followed");
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_lock_rejects_non_regular_entry() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("daemon.sock");
        let lock_path = tmp.path().join("daemon.sock.lock");
        let c_path = std::ffi::CString::new(lock_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        platform::EndpointLock::acquire(&sock_path)
            .expect_err("a non-regular lock entry must be rejected");
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_lock_rejects_preexisting_permissive_entry() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("daemon.sock");
        let lock_path = tmp.path().join("daemon.sock.lock");
        std::fs::write(&lock_path, b"").unwrap();
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o666)).unwrap();

        platform::EndpointLock::acquire(&sock_path)
            .expect_err("a lock entry accessible to other users must be rejected");

        // Restricting the entry restores acquisition without recreating it.
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _lock = platform::EndpointLock::acquire(&sock_path)
            .expect("a private pre-existing entry is usable");
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_lock_rejects_swappable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        // Group-writable without the sticky bit: any group member could
        // unlink and recreate the lock entry.
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
        let sock_path = shared.join("daemon.sock");

        platform::EndpointLock::acquire(&sock_path)
            .expect_err("a directory with replaceable entries must be rejected");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn endpoint_lock_supports_sticky_shared_directory() {
        use std::os::unix::fs::PermissionsExt;

        // The /tmp shape a documented external ZEROCLAW_SOCKET override can
        // point into: world-writable, but the sticky bit restricts unlink
        // and rename to the entry owner, so the lock inode is stable.
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let sock_path = shared.join("daemon.sock");

        let (listener, guard) = platform::bind(&sock_path).await.unwrap();
        assert!(
            tokio::net::UnixStream::connect(&sock_path).await.is_ok(),
            "an external socket path in a sticky shared directory must serve"
        );
        drop(listener);
        drop(guard);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_socket_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");

        let stale_listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        drop(stale_listener);
        assert!(sock_path.exists());

        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });

        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if tokio::net::UnixStream::connect(&sock_path).await.is_ok() {
                break;
            }
        }

        let stream = tokio::net::UnixStream::connect(&sock_path).await;
        assert!(
            stream.is_ok(),
            "should be able to connect after stale cleanup"
        );

        cancel.cancel();
        handle.await.unwrap().unwrap();
        assert!(
            !sock_path.exists(),
            "the listener should remove its own socket"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_does_not_unlink_replacement_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });

        wait_for_socket(&sock_path).await;
        std::fs::remove_file(&sock_path).unwrap();
        let replacement = tokio::net::UnixListener::bind(&sock_path).unwrap();

        cancel.cancel();
        handle.await.unwrap().unwrap();

        assert!(
            sock_path.exists(),
            "shutdown must preserve a replacement socket"
        );
        assert!(
            tokio::net::UnixStream::connect(&sock_path).await.is_ok(),
            "the replacement listener should remain reachable"
        );
        drop(replacement);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_approve_resolves_pending_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, test_client_count(), None).await;
        });
        wait_for_socket(&sock_path).await;

        let (mut reader, mut writer) = do_initialize(&sock_path).await;

        let (pending_tx, mut pending_rx) =
            tokio::sync::oneshot::channel::<zeroclaw_api::channel::ChannelApprovalResponse>();
        ctx.approval_pending
            .insert("test-req-1".to_string(), "unused".to_string(), pending_tx);

        let approve_params = serde_json::json!({
            "session_id": "unused",
            "request_id": "test-req-1",
            "decision": "allow_once",
        });
        writer
            .write_all(rpc_request(Method::SessionApprove, &approve_params, 10).as_bytes())
            .await
            .unwrap();

        let (_frame, result): (_, serde_json::Value) = read_result(&mut reader).await;
        assert_eq!(result["acknowledged"], true);

        let decision = pending_rx.try_recv().expect("decision should be resolved");
        assert_eq!(
            decision,
            zeroclaw_api::channel::ChannelApprovalResponse::Approve
        );

        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn client_count_tracks_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server_count = count.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, server_count, None).await;
        });

        wait_for_socket(&sock_path).await;

        assert_eq!(count.load(Ordering::Relaxed), 0);

        let s1 = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let s2 = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        wait_for_client_count(&count, 2).await;

        drop(s1);
        wait_for_client_count(&count, 1).await;

        drop(s2);
        wait_for_client_count(&count, 0).await;

        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_closes_client_connection_despite_parked_writer_sender() {
        let tmp = tempfile::tempdir().unwrap();
        let (event_tx, _event_rx) = tokio::sync::broadcast::channel::<serde_json::Value>(16);
        let ctx = test_ctx_with_event_tx(tmp.path(), event_tx.clone());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server_count = count.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, server_count, None).await;
        });
        wait_for_socket(&sock_path).await;

        let (mut reader, mut writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;

        // Park a live writer-sender clone inside the detached logs
        // forwarder task; a cancelled daemon must close the connection
        // even while this holder keeps the writer channel open.
        writer
            .write_all(rpc_request(Method::LogsSubscribe, &serde_json::json!({}), 2).as_bytes())
            .await
            .unwrap();
        let (_frame, result): (_, serde_json::Value) = read_result(&mut reader).await;
        assert_eq!(result["subscribed"], true);

        cancel.cancel();

        // The client write half stays open: EOF must come purely from the
        // server-side half-close.
        let mut line = String::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .expect("cancelled daemon must half-close the client connection");
        assert_eq!(read.unwrap(), 0, "client should observe EOF, got: {line:?}");

        wait_for_client_count(&count, 0).await;

        drop(writer);
    }

    /// Read frames until the response carrying `id` arrives, skipping the
    /// notifications a turn emits on the way. A closed connection is reported
    /// as such rather than as a parse failure.
    #[cfg(unix)]
    async fn read_response_with_id(
        reader: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
        id: u64,
    ) -> serde_json::Value {
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await.unwrap();
            assert_ne!(
                read, 0,
                "connection closed before the response to request {id} arrived"
            );
            let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            if frame["id"] == serde_json::json!(id) {
                return frame;
            }
        }
    }

    /// A prompt runs on a handle that shares the connection generation token.
    /// Dropping that handle on normal completion must not end the connection.
    #[cfg(unix)]
    #[tokio::test]
    async fn completed_prompt_keeps_the_local_connection_serving() {
        use crate::rpc::dispatch::connection_test_support::{
            IMMEDIATE_SID, fixture, insert_immediate_session,
        };

        let tmp = tempfile::tempdir().unwrap();
        let fixture = fixture(tmp.path()).await;
        insert_immediate_session(&fixture.ctx, tmp.path()).await;
        let sock_path = fixture.ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));

        let server_cancel = cancel.clone();
        let server_ctx = Arc::clone(&fixture.ctx);
        let server_count = Arc::clone(&count);
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, server_count, None).await;
        });

        wait_for_socket(&sock_path).await;
        let (mut reader, mut writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;

        writer
            .write_all(
                rpc_request(
                    Method::SessionPrompt,
                    &serde_json::json!({"session_id": IMMEDIATE_SID, "prompt": "run"}),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let prompt = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_response_with_id(&mut reader, 2),
        )
        .await
        .expect("the prompt should complete and answer its request");
        assert!(
            prompt["error"].is_null(),
            "unexpected prompt error: {prompt}"
        );

        writer
            .write_all(rpc_request(Method::Health, &serde_json::json!({}), 3).as_bytes())
            .await
            .unwrap();
        let health = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_response_with_id(&mut reader, 3),
        )
        .await
        .expect("a completed prompt must leave its connection open for the next request");
        assert!(
            health["error"].is_null(),
            "unexpected health error: {health}"
        );
        assert_eq!(
            count.load(Ordering::Relaxed),
            1,
            "the connection must still be counted after its prompt finished"
        );

        cancel.cancel();
        wait_for_client_count(&count, 0).await;
        drop(writer);
    }

    #[cfg(unix)]
    async fn assert_reload_drains_local_connection_generation() {
        use crate::rpc::dispatch::connection_test_support::{QUEUED_SID, RUNNING_SID, fixture};

        let tmp = tempfile::tempdir().unwrap();
        let fixture = fixture(tmp.path()).await;
        let sock_path = fixture.ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let queued_guard = fixture
            .ctx
            .sessions
            .session_queue
            .acquire(QUEUED_SID)
            .await
            .expect("test should hold the queued session actor");

        let server_cancel = cancel.clone();
        let server_ctx = Arc::clone(&fixture.ctx);
        let server_count = Arc::clone(&count);
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, server_count, None).await;
        });

        wait_for_socket(&sock_path).await;
        let (_reader, mut writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;
        writer
            .write_all(
                rpc_request(
                    Method::SessionPrompt,
                    &serde_json::json!({"session_id": RUNNING_SID, "prompt": "run"}),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), fixture.provider_started.notified())
            .await
            .expect("running prompt should reach the provider");

        writer
            .write_all(
                rpc_request(
                    Method::SessionPrompt,
                    &serde_json::json!({"session_id": QUEUED_SID, "prompt": "queue"}),
                    3,
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while fixture
                .ctx
                .sessions
                .session_queue
                .queue_depth(QUEUED_SID)
                .await
                < 2
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("second prompt should be waiting in the session actor queue");

        cancel.cancel();
        wait_for_client_count(&count, 0).await;

        assert!(
            fixture
                .provider_dropped
                .load(std::sync::atomic::Ordering::Acquire),
            "reload must cancel and join the running provider future"
        );
        assert_eq!(
            fixture
                .queued_provider_calls
                .load(std::sync::atomic::Ordering::Acquire),
            0,
            "a queued prompt from the closed generation must never execute"
        );
        assert_eq!(
            fixture
                .ctx
                .sessions
                .session_queue
                .queue_depth(QUEUED_SID)
                .await,
            1,
            "only the deliberate test holder should remain queued"
        );
        assert!(!fixture.ctx.sessions.has_inflight_turn(RUNNING_SID));
        drop(queued_guard);
        drop(writer);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reload_drains_running_and_queued_prompts_for_local_connection_generation() {
        assert_reload_drains_local_connection_generation().await;
    }

    /// When the retiring generation releases its cleanup, relative to the
    /// listener's forced-abort deadline (`rpc::CONNECTION_DRAIN_GRACE`).
    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Gen1Release {
        /// Cleanup returns while the listener is still draining cooperatively.
        BeforeForcedDeadline,
        /// Cleanup is still running when the listener force-aborts the
        /// connection, so the replacement generation may only be admitted on
        /// proof that the nested turn task itself has ended.
        AfterForcedDeadline,
    }

    #[cfg(unix)]
    async fn assert_reload_replacement_generation_waits_for_durable_session_prompt_local(
        release: Gen1Release,
    ) {
        use crate::rpc::dispatch::connection_test_support::insert_session;
        use async_trait::async_trait;
        use std::sync::atomic::AtomicBool;
        use tokio::sync::Notify;
        use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
        use zeroclaw_api::model_provider::ModelProvider;
        use zeroclaw_infra::session_queue::SessionActorQueue;

        const DURABLE_SID: &str = "durable-reload-session";

        struct HoldOnDrop {
            allow_finish: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
            is_running: Arc<AtomicBool>,
            log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        }

        impl Drop for HoldOnDrop {
            fn drop(&mut self) {
                self.log.lock().unwrap().push("gen1_unwind_start");
                let (lock, cvar) = &*self.allow_finish;
                let mut finished = lock.lock().unwrap();
                while !*finished {
                    finished = cvar.wait(finished).unwrap();
                }
                self.is_running.store(false, Ordering::SeqCst);
                self.log.lock().unwrap().push("gen1_ended");
            }
        }

        struct BlockingGen1Provider {
            started: Arc<Notify>,
            allow_finish: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
            is_running: Arc<AtomicBool>,
            log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        }

        #[async_trait]
        impl ModelProvider for BlockingGen1Provider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                self.is_running.store(true, Ordering::SeqCst);
                self.log.lock().unwrap().push("gen1_started");
                let _drop_guard = HoldOnDrop {
                    allow_finish: Arc::clone(&self.allow_finish),
                    is_running: Arc::clone(&self.is_running),
                    log: Arc::clone(&self.log),
                };
                self.started.notify_one();
                std::future::pending::<()>().await;
                Ok("gen1 finished".to_string())
            }
        }

        impl Attributable for BlockingGen1Provider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "blocking-gen1"
            }
        }

        struct ObservantGen2Provider {
            gen1_is_running: Arc<AtomicBool>,
            started: Arc<Notify>,
            overlap_detected: Arc<AtomicBool>,
            log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        }

        #[async_trait]
        impl ModelProvider for ObservantGen2Provider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                if self.gen1_is_running.load(Ordering::SeqCst) {
                    self.overlap_detected.store(true, Ordering::SeqCst);
                    self.log.lock().unwrap().push("OVERLAP_DETECTED");
                }
                self.log.lock().unwrap().push("gen2_started");
                self.started.notify_one();
                self.log.lock().unwrap().push("gen2_ended");
                Ok("gen2 finished".to_string())
            }
        }

        impl Attributable for ObservantGen2Provider {
            fn role(&self) -> Role {
                Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
            }
            fn alias(&self) -> &str {
                "observant-gen2"
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("daemon.sock");
        let chat_backend = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );

        let gen1_started = Arc::new(Notify::new());
        let allow_gen1_finish = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let gen1_is_running = Arc::new(AtomicBool::new(false));
        let gen2_started = Arc::new(Notify::new());
        let overlap_detected = Arc::new(AtomicBool::new(false));
        let gen1_listener_exited = Arc::new(AtomicBool::new(false));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));

        // Generation 1 setup
        let config1 = zeroclaw_config::schema::Config {
            data_dir: tmp.path().to_path_buf(),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        let queue1 = Arc::new(SessionActorQueue::new(4, 30, 60));
        let sessions1 = Arc::new(SessionStore::new(64, queue1));
        let ctx1 = RpcContext::for_persistence_tests(
            config1,
            sessions1,
            Some(chat_backend.clone() as Arc<dyn zeroclaw_infra::session_backend::SessionBackend>),
            None,
        );

        insert_session(
            &ctx1,
            tmp.path(),
            DURABLE_SID,
            Box::new(BlockingGen1Provider {
                started: Arc::clone(&gen1_started),
                allow_finish: Arc::clone(&allow_gen1_finish),
                is_running: Arc::clone(&gen1_is_running),
                log: Arc::clone(&log),
            }),
        )
        .await;

        let cancel1 = CancellationToken::new();
        let count1 = Arc::new(AtomicUsize::new(0));
        let cancel1_for_listener = cancel1.clone();
        let ctx1_for_listener = Arc::clone(&ctx1);
        let count1_for_listener = Arc::clone(&count1);

        let gen1_listener_handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(
                ctx1_for_listener,
                cancel1_for_listener,
                count1_for_listener,
                None,
            )
            .await
        });

        wait_for_socket(&sock_path).await;
        let (_reader1, mut writer1) = do_initialize(&sock_path).await;
        wait_for_client_count(&count1, 1).await;

        // Send prompt to Generation 1
        writer1
            .write_all(
                rpc_request(
                    Method::SessionPrompt,
                    &serde_json::json!({"session_id": DURABLE_SID, "prompt": "prompt 1"}),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), gen1_started.notified())
            .await
            .expect("Gen 1 prompt should reach provider");

        assert!(
            gen1_is_running.load(Ordering::SeqCst),
            "Gen 1 prompt must be running"
        );

        // Trigger reload on Generation 1
        cancel1.cancel();

        // Give any spurious eager exit a moment to trigger (without the fix, listener would return immediately)
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !gen1_listener_handle.is_finished(),
            "Gen 1 listener must NOT finish while prompt is held in cancellation"
        );
        assert!(
            gen1_is_running.load(Ordering::SeqCst),
            "Gen 1 prompt must remain active while draining"
        );

        // Spawn replacement generation (Generation 2) task.
        // It awaits Generation 1 listener exit, exactly like daemon reload / supervisor handoff,
        // then runs its own listener and attempts to prompt the same durable session.
        let tmp_path = tmp.path().to_path_buf();
        let chat_backend2 = chat_backend.clone();
        let gen1_is_running_for_gen2 = Arc::clone(&gen1_is_running);
        let gen2_started_clone = Arc::clone(&gen2_started);
        let overlap_detected_clone = Arc::clone(&overlap_detected);
        let log_clone = Arc::clone(&log);
        let sock_path2 = sock_path.clone();
        let count1_for_gen2 = Arc::clone(&count1);
        let gen1_listener_exited_for_gen2 = Arc::clone(&gen1_listener_exited);

        let gen2_task = zeroclaw_spawn::spawn!(async move {
            // Gen 2 waits for Gen 1 listener to cleanly shut down
            gen1_listener_handle
                .await
                .unwrap()
                .expect("Gen 1 listener should exit Ok");
            gen1_listener_exited_for_gen2.store(true, Ordering::SeqCst);

            // The listener returning is not admission: a force-aborted
            // connection leaves its turn task unwinding. Gate on the daemon's
            // own reload drain, which is what production waits on.
            assert_eq!(
                crate::daemon::await_rpc_connection_drain_with(
                    || count1_for_gen2.load(std::sync::atomic::Ordering::Relaxed)
                )
                .await,
                crate::daemon::RpcDrain::Complete,
                "the retiring generation must finish draining within the reload budget"
            );

            let config2 = zeroclaw_config::schema::Config {
                data_dir: tmp_path.clone(),
                config_path: tmp_path.join("config.toml"),
                ..Default::default()
            };
            let queue2 = Arc::new(SessionActorQueue::new(4, 30, 60));
            let sessions2 = Arc::new(SessionStore::new(64, queue2));
            let ctx2 = RpcContext::for_persistence_tests(
                config2,
                sessions2,
                Some(chat_backend2 as Arc<dyn zeroclaw_infra::session_backend::SessionBackend>),
                None,
            );

            insert_session(
                &ctx2,
                &tmp_path,
                DURABLE_SID,
                Box::new(ObservantGen2Provider {
                    gen1_is_running: gen1_is_running_for_gen2,
                    started: gen2_started_clone,
                    overlap_detected: overlap_detected_clone,
                    log: log_clone,
                }),
            )
            .await;

            let cancel2 = CancellationToken::new();
            let count2 = Arc::new(AtomicUsize::new(0));
            let cancel2_for_listener = cancel2.clone();
            let handle2 = zeroclaw_spawn::spawn!(async move {
                run_local_listener(ctx2, cancel2_for_listener, count2, None).await
            });

            wait_for_socket(&sock_path2).await;
            let (_reader2, mut writer2) = do_initialize(&sock_path2).await;

            writer2
                .write_all(
                    rpc_request(
                        Method::SessionPrompt,
                        &serde_json::json!({"session_id": DURABLE_SID, "prompt": "prompt 2"}),
                        3,
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // Wait for Gen 2 prompt to execute
            let _ = tokio::time::sleep(Duration::from_millis(150)).await;

            cancel2.cancel();
            handle2
                .await
                .unwrap()
                .expect("Gen 2 listener should exit Ok");
            drop(writer2);
        });

        // While Gen 1 is held in cancellation, verify Gen 2 has not started its
        // prompt. Observations are recorded here and asserted after the release
        // below: the fixture parks a worker thread until it is released, so an
        // assertion that fails while it is held would hang the run instead of
        // reporting the failure.
        let forced_observation = match release {
            Gen1Release::BeforeForcedDeadline => None,
            Gen1Release::AfterForcedDeadline => {
                let exited = tokio::time::timeout(Duration::from_secs(30), async {
                    while !gen1_listener_exited.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .is_ok();
                Some((exited, count1.load(Ordering::Relaxed)))
            }
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let gen1_held = gen1_is_running.load(Ordering::SeqCst);
        let log_while_held = log.lock().unwrap().clone();

        // Now allow Gen 1 prompt to complete its cooperative cancellation unwind
        {
            let (lock, cvar) = &*allow_gen1_finish;
            let mut finished = lock.lock().unwrap();
            *finished = true;
            cvar.notify_all();
        }

        if let Some((exited, counted)) = forced_observation {
            assert!(
                exited,
                "the Gen 1 listener must force-abort its connection and exit"
            );
            assert!(
                counted > 0,
                "a force-aborted connection must stay counted while its turn task unwinds"
            );
        }
        assert!(gen1_held, "Gen 1 prompt must still be held");
        assert_eq!(
            log_while_held,
            vec!["gen1_started", "gen1_unwind_start"],
            "Prompt 2 must not have started yet"
        );

        // Gen 2 task should now complete cleanly
        tokio::time::timeout(Duration::from_secs(10), gen2_task)
            .await
            .expect("Gen 2 reload handoff should finish within timeout")
            .expect("Gen 2 task should not panic");

        assert!(
            !overlap_detected.load(Ordering::SeqCst),
            "Prompt 2 must not overlap with Prompt 1 on durable session"
        );
        let final_log = log.lock().unwrap().clone();
        assert_eq!(
            final_log,
            vec![
                "gen1_started",
                "gen1_unwind_start",
                "gen1_ended",
                "gen2_started",
                "gen2_ended"
            ],
            "Generations must execute sequentially with Gen 1 fully drained before Gen 2 begins"
        );

        drop(writer1);
    }

    #[cfg(unix)]
    #[test]
    fn reload_replacement_generation_waits_for_durable_session_prompt_local() {
        std::thread::Builder::new()
            .name("local-reload-durable-session".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(
                        assert_reload_replacement_generation_waits_for_durable_session_prompt_local(
                            Gen1Release::BeforeForcedDeadline,
                        ),
                    );
            })
            .unwrap()
            .join()
            .expect("local reload durable session test thread should not panic");
    }

    /// The forced half of the same handoff: Gen 1 cleanup is still running when
    /// the listener force-aborts the connection it accepted. Admission of Gen 2
    /// must wait for the nested turn task to end, not for the abort to be
    /// requested.
    #[cfg(unix)]
    #[test]
    fn forced_reload_replacement_generation_waits_for_durable_session_prompt_local() {
        std::thread::Builder::new()
            .name("local-forced-reload-durable-session".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(
                        assert_reload_replacement_generation_waits_for_durable_session_prompt_local(
                            Gen1Release::AfterForcedDeadline,
                        ),
                    );
            })
            .unwrap()
            .join()
            .expect("local forced reload durable session test thread should not panic");
    }

    #[tokio::test]
    async fn cancellation_interrupts_non_reading_peer_write_and_bounds_shutdown() {
        let (server, mut non_reading_peer) = tokio::io::duplex(1);
        let (writer_tx, writer_rx) = mpsc::channel::<String>(1);
        let (_terminal_tx, terminal_rx) = mpsc::channel::<TerminalFrame>(1);
        let cancel = CancellationToken::new();
        let writer_cancel = cancel.clone();
        // The write deadline is far longer than the test, so cancellation,
        // not the timeout, is what releases the writer here.
        let writer_task = zeroclaw_spawn::spawn!(run_writer(
            server,
            writer_rx,
            terminal_rx,
            writer_cancel,
            WriterTimeouts {
                write: Duration::from_secs(600),
                shutdown: Duration::from_millis(50),
            },
            "test".to_string(),
        ));

        // Preload a frame larger than the duplex capacity. With the peer
        // reading only the first byte and then stopping, `write_all` cannot
        // finish.
        writer_tx.send("x".repeat(64 * 1024)).await.unwrap();
        let mut first_byte = [0_u8; 1];
        tokio::time::timeout(
            Duration::from_millis(250),
            non_reading_peer.read_exact(&mut first_byte),
        )
        .await
        .expect("writer must start the queued frame")
        .expect("read first queued byte");
        assert_eq!(first_byte, [b'x']);
        assert!(
            !writer_task.is_finished(),
            "writer must be pending on the non-reading local peer"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(250), writer_task)
            .await
            .expect("cancellation and bounded shutdown must release the writer")
            .expect("writer task must not panic");

        // Keep the sender alive through cancellation: EOF must result from
        // releasing the stream, not from closing the writer queue.
        let mut buffered = Vec::new();
        tokio::time::timeout(
            Duration::from_millis(250),
            non_reading_peer.read_to_end(&mut buffered),
        )
        .await
        .expect("released local stream must reach EOF")
        .expect("read buffered prefix");
        drop(writer_tx);
    }

    #[tokio::test]
    async fn write_timeout_cancels_the_connection_of_a_peer_that_stops_reading() {
        let (server, mut non_reading_peer) = tokio::io::duplex(1);
        let (writer_tx, writer_rx) = mpsc::channel::<String>(4);
        let (_terminal_tx, terminal_rx) = mpsc::channel::<TerminalFrame>(1);
        let cancel = CancellationToken::new();
        let writer_cancel = cancel.clone();
        let writer_task = zeroclaw_spawn::spawn!(run_writer(
            server,
            writer_rx,
            terminal_rx,
            writer_cancel,
            WriterTimeouts {
                write: Duration::from_millis(100),
                shutdown: Duration::from_millis(50),
            },
            "test".to_string(),
        ));

        writer_tx.send("x".repeat(64 * 1024)).await.unwrap();
        let mut first_byte = [0_u8; 1];
        tokio::time::timeout(
            Duration::from_millis(500),
            non_reading_peer.read_exact(&mut first_byte),
        )
        .await
        .expect("writer must start the queued frame")
        .expect("read first queued byte");

        // Nothing else is read, so the write stalls and its deadline must
        // tear the connection down rather than park the writer forever.
        tokio::time::timeout(Duration::from_secs(2), cancel.cancelled())
            .await
            .expect("a stalled write cancels the connection");
        tokio::time::timeout(Duration::from_secs(1), writer_task)
            .await
            .expect("the writer ends after a stalled write")
            .expect("writer task must not panic");
        drop(writer_tx);
    }

    /// A stream whose every write fails, as a write to a peer that can no
    /// longer receive does.
    struct BrokenPipeWriter;

    impl AsyncWrite for BrokenPipeWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_error_cancels_the_connection() {
        let (writer_tx, writer_rx) = mpsc::channel::<String>(4);
        let (_terminal_tx, terminal_rx) = mpsc::channel::<TerminalFrame>(1);
        let cancel = CancellationToken::new();
        let writer_cancel = cancel.clone();
        let writer_task = zeroclaw_spawn::spawn!(run_writer(
            BrokenPipeWriter,
            writer_rx,
            terminal_rx,
            writer_cancel,
            // The write deadline is far longer than the test, so only the
            // write error can end the connection here.
            WriterTimeouts {
                write: Duration::from_secs(600),
                shutdown: Duration::from_millis(50),
            },
            "test".to_string(),
        ));

        writer_tx.send("frame".to_string()).await.unwrap();

        // The dispatcher ignores failed sends, so without this the connection
        // would keep reading and running requests it can no longer answer.
        tokio::time::timeout(Duration::from_secs(1), cancel.cancelled())
            .await
            .expect("a failed write cancels the connection");
        tokio::time::timeout(Duration::from_secs(1), writer_task)
            .await
            .expect("the writer ends after a failed write")
            .expect("writer task must not panic");
        drop(writer_tx);
    }

    /// Linux fails a write to a Unix socket whose peer shut down its read
    /// side (`EPIPE`). macOS accepts and buffers such writes, so there the
    /// half-close is not detected from a successful write: the connection is
    /// retired only if later writes fill the buffer and stall past the write
    /// deadline, as in `stalled_reader_is_dropped_while_other_connections_proceed`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn half_closed_peer_retires_its_connection_after_a_write_error() {
        use std::os::fd::AsRawFd;

        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server_count = count.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener_with_limits(
                server_ctx,
                server_cancel,
                server_count,
                None,
                LocalListenerLimits {
                    max_connections: 8,
                    // Longer than the wait below, so the write deadline
                    // cannot be what closes the connection.
                    write_timeout: Duration::from_secs(30),
                    initialize_timeout: LOCAL_INITIALIZE_TIMEOUT,
                    frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
                },
            )
            .await;
        });
        wait_for_socket(&sock_path).await;

        let (reader, mut writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;

        // Stop receiving but keep the sending side open.
        let fd = reader.get_ref().as_ref().as_raw_fd();
        // SAFETY: `fd` is the open socket owned by `reader`, which outlives
        // this call; `shutdown` does not close or invalidate it.
        let rc = unsafe { libc::shutdown(fd, libc::SHUT_RD) };
        assert_eq!(rc, 0, "shutdown(SHUT_RD) failed");

        // The daemon's answer to this request is the write that fails.
        writer
            .write_all(rpc_request(Method::Status, &serde_json::json!({}), 2).as_bytes())
            .await
            .unwrap();

        wait_for_client_count(&count, 0).await;

        drop(writer);
        drop(reader);
        cancel.cancel();
    }

    #[tokio::test]
    async fn terminal_frame_is_written_ahead_of_queued_frames_then_the_stream_ends() {
        let (server, mut peer) = tokio::io::duplex(64 * 1024);
        let (writer_tx, writer_rx) = mpsc::channel::<String>(4);
        let (terminal_tx, terminal_rx) = mpsc::channel::<TerminalFrame>(1);
        let (written, written_rx) = tokio::sync::oneshot::channel();

        // Both are ready before the writer starts, so the terminal lane's
        // priority, not arrival order, decides what the peer sees.
        writer_tx
            .send(r#"{"jsonrpc":"2.0","result":{},"id":1}"#.to_string())
            .await
            .unwrap();
        terminal_tx
            .send(TerminalFrame {
                line: frame_too_large_line(),
                written,
            })
            .await
            .unwrap();
        let writer_task = zeroclaw_spawn::spawn!(run_writer(
            server,
            writer_rx,
            terminal_rx,
            CancellationToken::new(),
            WriterTimeouts {
                write: Duration::from_secs(5),
                shutdown: Duration::from_secs(1),
            },
            "test".to_string(),
        ));

        tokio::time::timeout(Duration::from_secs(1), written_rx)
            .await
            .expect("the terminal frame is acknowledged")
            .expect("the writer reports the terminal frame written");
        let mut received = String::new();
        tokio::time::timeout(Duration::from_secs(1), peer.read_to_string(&mut received))
            .await
            .expect("the stream ends after the terminal frame")
            .expect("read the terminal frame");
        assert_eq!(
            received.lines().count(),
            1,
            "only the terminal frame: {received}"
        );
        let frame: serde_json::Value = serde_json::from_str(received.trim()).unwrap();
        assert_eq!(
            frame["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::INVALID_REQUEST
        );
        assert_eq!(frame["error"]["data"]["reason"], "frame_too_large");
        assert!(frame["id"].is_null());
        tokio::time::timeout(Duration::from_secs(1), writer_task)
            .await
            .expect("the writer stops after its terminal frame")
            .expect("writer task must not panic");
        drop(writer_tx);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_frame_gets_frame_too_large_then_eof() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener(server_ctx, server_cancel, test_client_count(), None).await;
        });
        wait_for_socket(&sock_path).await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(reader);
        // 9 MiB in one line. The daemon stops reading at the limit, so the
        // rest of the write may never complete; it runs on its own task.
        let oversized_frame = zeroclaw_spawn::spawn!(async move {
            let mut frame = vec![b'a'; 9 * 1024 * 1024];
            frame.push(b'\n');
            let _ = writer.write_all(&frame).await;
            writer
        });

        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .expect("the daemon answers an oversized frame")
            .expect("read the error frame");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            frame["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::INVALID_REQUEST,
            "{frame}"
        );
        assert_eq!(frame["error"]["data"]["reason"], "frame_too_large");
        assert_eq!(frame["error"]["data"]["limit_bytes"], MAX_FRAME_BYTES);
        assert!(frame["id"].is_null(), "{frame}");

        let mut rest = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut rest))
            .await
            .expect("the connection closes after the error");
        assert!(
            is_closed_by_peer(&read),
            "the connection closes after the error: {read:?} {rest}"
        );

        oversized_frame.abort();
        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_reader_is_dropped_while_other_connections_proceed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server_count = count.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener_with_limits(
                server_ctx,
                server_cancel,
                server_count,
                None,
                LocalListenerLimits {
                    max_connections: 8,
                    write_timeout: Duration::from_secs(2),
                    initialize_timeout: LOCAL_INITIALIZE_TIMEOUT,
                    frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
                },
            )
            .await;
        });
        wait_for_socket(&sock_path).await;

        // The stalled client floods requests and never reads a response, so
        // the daemon's writes to it back up and hit the deadline.
        let (mut stalled_reader, mut stalled_writer) = do_initialize(&sock_path).await;
        let flood = zeroclaw_spawn::spawn!(async move {
            let request = rpc_request(Method::Status, &serde_json::json!({}), 2);
            for _ in 0..50_000 {
                if stalled_writer.write_all(request.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        wait_for_client_count(&count, 1).await;

        // Another client is served normally while the first is stalled.
        let (mut reader, mut writer) = do_initialize(&sock_path).await;
        writer
            .write_all(rpc_request(Method::Status, &serde_json::json!({}), 2).as_bytes())
            .await
            .unwrap();
        let (_frame, _status): (_, StatusResult) =
            tokio::time::timeout(Duration::from_secs(1), read_result(&mut reader))
                .await
                .expect("a healthy client is answered while another is stalled");
        assert_eq!(count.load(Ordering::Relaxed), 2);

        // The stalled connection is closed at its write deadline; the healthy
        // one stays open.
        wait_for_client_count(&count, 1).await;
        let mut drained = Vec::new();
        let read = tokio::time::timeout(
            Duration::from_secs(10),
            stalled_reader.read_to_end(&mut drained),
        )
        .await
        .expect("the stalled client reaches end of stream");
        // `read_to_end` reports the byte count it drained, so only an error
        // other than a reset means the connection was not closed.
        assert!(
            read.is_ok() || is_closed_by_peer(&read),
            "the stalled client's connection is closed: {read:?}"
        );
        writer
            .write_all(rpc_request(Method::Status, &serde_json::json!({}), 3).as_bytes())
            .await
            .unwrap();
        let (_frame, _status): (_, StatusResult) =
            tokio::time::timeout(Duration::from_secs(1), read_result(&mut reader))
                .await
                .expect("the healthy client is still served");

        flood.abort();
        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connections_past_the_ceiling_get_a_diagnostic_and_are_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server_count = count.clone();
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener_with_limits(
                server_ctx,
                server_cancel,
                server_count,
                None,
                LocalListenerLimits {
                    max_connections: 1,
                    write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
                    initialize_timeout: LOCAL_INITIALIZE_TIMEOUT,
                    frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
                },
            )
            .await;
        });
        wait_for_socket(&sock_path).await;

        let first = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        wait_for_client_count(&count, 1).await;

        let refused = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let mut refused = tokio::io::BufReader::new(refused);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), refused.read_line(&mut line))
            .await
            .expect("a refused client is told why")
            .expect("read the refusal");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            frame["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::CONNECTION_LIMIT_REACHED,
            "{frame}"
        );
        assert_eq!(frame["error"]["data"]["limit"], 1);
        assert!(
            frame["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("rpc.max_local_connections")),
            "the diagnostic names the setting: {frame}"
        );
        let mut rest = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), refused.read_line(&mut rest))
            .await
            .expect("the refused connection closes")
            .expect("read end of stream");
        assert_eq!(read, 0);
        assert_eq!(
            count.load(Ordering::Relaxed),
            1,
            "a refused client is never counted as connected"
        );

        // Closing the first connection frees its slot.
        drop(first);
        wait_for_client_count(&count, 0).await;
        let (_reader, _writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;

        cancel.cancel();
    }

    /// Start a listener with `limits` on a fresh context.
    #[cfg(unix)]
    async fn listener_with_limits(
        tmp: &tempfile::TempDir,
        limits: LocalListenerLimits,
    ) -> (std::path::PathBuf, Arc<AtomicUsize>, CancellationToken) {
        listener_on(test_ctx(tmp.path()), limits).await
    }

    /// Start a listener with `limits` on `ctx`.
    #[cfg(unix)]
    async fn listener_on(
        ctx: Arc<RpcContext>,
        limits: LocalListenerLimits,
    ) -> (std::path::PathBuf, Arc<AtomicUsize>, CancellationToken) {
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let (server_cancel, server_count) = (cancel.clone(), count.clone());
        zeroclaw_spawn::spawn!(async move {
            let _ = run_local_listener_with_limits(ctx, server_cancel, server_count, None, limits)
                .await;
        });
        wait_for_socket(&sock_path).await;
        (sock_path, count, cancel)
    }

    /// Every line the server sends before end of stream, which must arrive
    /// `within` the deadline.
    #[cfg(unix)]
    async fn lines_until_eof(
        reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
        within: Duration,
    ) -> Vec<String> {
        tokio::time::timeout(within, async {
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => return lines,
                    Ok(_) => lines.push(line),
                }
            }
        })
        .await
        .expect("the server closes the connection in time")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_client_that_never_initializes_is_closed_and_its_slot_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let (sock_path, count, cancel) = listener_with_limits(
            &tmp,
            LocalListenerLimits {
                max_connections: 1,
                write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
                initialize_timeout: Duration::from_millis(300),
                frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
            },
        )
        .await;

        // It takes the only slot and sends nothing, so nothing is ever written
        // to it and the write deadline never starts.
        let silent = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        wait_for_client_count(&count, 1).await;
        let mut silent = tokio::io::BufReader::new(silent);
        let lines = lines_until_eof(&mut silent, Duration::from_secs(5)).await;
        assert!(lines.is_empty(), "closed without a reply: {lines:?}");
        wait_for_client_count(&count, 0).await;

        let (_reader, _writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;
        cancel.cancel();
    }

    /// An `initialize` that arrives in time but is still authenticating when
    /// the deadline passes ends the connection, rather than completing late.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_initialize_still_authenticating_at_the_deadline_is_closed_and_its_slot_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        // Never released: the authentication stays parked past the deadline.
        let (arrived, _release) = ctx.auth.pause_next_authentication();
        let (sock_path, count, cancel) = listener_on(
            ctx,
            LocalListenerLimits {
                max_connections: 1,
                write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
                initialize_timeout: Duration::from_millis(400),
                frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
            },
        )
        .await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        wait_for_client_count(&count, 1).await;
        let (read_half, mut write_half) = stream.into_split();
        write_half
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocol_version\":1}}\n",
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), arrived.notified())
            .await
            .expect("authentication starts before the deadline");
        let mut reader = tokio::io::BufReader::new(read_half);
        let lines = lines_until_eof(&mut reader, Duration::from_secs(5)).await;
        assert!(lines.is_empty(), "no late initialize result: {lines:?}");
        wait_for_client_count(&count, 0).await;

        let (_reader, _writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;
        drop(write_half);
        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_frame_dribbled_past_its_read_deadline_is_closed_and_its_slot_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let frame_read_timeout = Duration::from_millis(500);
        let (sock_path, count, cancel) = listener_with_limits(
            &tmp,
            LocalListenerLimits {
                max_connections: 1,
                write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
                initialize_timeout: LOCAL_INITIALIZE_TIMEOUT,
                frame_read_timeout,
            },
        )
        .await;

        let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        wait_for_client_count(&count, 1).await;
        let (read_half, mut write_half) = stream.into_split();
        // A frame that is started and never finished: one byte every 100 ms,
        // no newline, for far longer than the deadline. Steady progress must
        // not keep extending it.
        let started = std::time::Instant::now();
        let dribble = zeroclaw_spawn::spawn!(async move {
            let _ = write_half.write_all(b"{\"jsonrpc\"").await;
            for _ in 0..50 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if write_half.write_all(b" ").await.is_err() {
                    break;
                }
            }
            write_half
        });
        let mut reader = tokio::io::BufReader::new(read_half);
        let lines = lines_until_eof(&mut reader, Duration::from_secs(4)).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2500),
            "closed at the deadline counted from the first byte, not the last: {elapsed:?}"
        );
        assert_eq!(lines.len(), 1, "one closing error: {lines:?}");
        let frame: serde_json::Value = serde_json::from_str(lines[0].trim()).unwrap();
        assert_eq!(
            frame["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::INVALID_REQUEST,
            "{frame}"
        );
        assert_eq!(frame["error"]["data"]["reason"], "frame_timeout", "{frame}");
        assert_eq!(frame["error"]["data"]["limit_ms"], 500, "{frame}");
        assert!(frame["id"].is_null(), "{frame}");
        drop(dribble);
        wait_for_client_count(&count, 0).await;

        let (_reader, _writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;
        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_initialized_client_may_stay_idle_past_both_deadlines() {
        let tmp = tempfile::tempdir().unwrap();
        let (sock_path, _count, cancel) = listener_with_limits(
            &tmp,
            LocalListenerLimits {
                max_connections: 1,
                write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
                initialize_timeout: Duration::from_millis(200),
                frame_read_timeout: Duration::from_millis(200),
            },
        )
        .await;

        let (mut reader, mut writer) = do_initialize(&sock_path).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"no/such/method\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("the idle client is still served")
            .expect("read the reply");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(frame["id"], 2, "{frame}");
        cancel.cancel();
    }

    #[test]
    fn listener_limits_come_from_the_rpc_section() {
        let mut config = Config::default();
        assert_eq!(
            LocalListenerLimits::from_config(&config).max_connections,
            512
        );
        config.rpc.max_local_connections = 0;
        assert_eq!(
            LocalListenerLimits::from_config(&config).max_connections,
            1,
            "a zero ceiling still admits one connection"
        );
        assert_eq!(
            LocalListenerLimits::from_config(&config).write_timeout,
            LOCAL_PEER_WRITE_TIMEOUT
        );
        let limits = LocalListenerLimits::from_config(&config);
        assert_eq!(limits.initialize_timeout, LOCAL_INITIALIZE_TIMEOUT);
        assert_eq!(limits.frame_read_timeout, LOCAL_FRAME_READ_TIMEOUT);
        config.rpc.max_local_connections = usize::MAX;
        let limits = LocalListenerLimits::from_config(&config);
        assert_eq!(limits.max_connections, tokio::sync::Semaphore::MAX_PERMITS);
        // The clamped value must build the semaphore the listener uses.
        let _ = tokio::sync::Semaphore::new(limits.max_connections);
    }

    /// Connect to the listener's named pipe, retrying until the server has a
    /// pending instance ready.
    #[cfg(windows)]
    async fn open_pipe_client(pipe_name: &str) -> tokio::net::windows::named_pipe::NamedPipeClient {
        use tokio::net::windows::named_pipe::ClientOptions;

        for _ in 0..250 {
            match ClientOptions::new().open(pipe_name) {
                Ok(client) => return client,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        panic!("named pipe {pipe_name} never accepted a client");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_oversized_frame_gets_frame_too_large_then_close() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let pipe_name = socket_path(&ctx.config.read())
            .to_string_lossy()
            .into_owned();
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });

        let client = open_pipe_client(&pipe_name).await;
        let (read_half, mut write_half) = tokio::io::split(client);
        let mut reader = tokio::io::BufReader::new(read_half);
        let oversized_frame = zeroclaw_spawn::spawn!(async move {
            let mut frame = vec![b'a'; 9 * 1024 * 1024];
            frame.push(b'\n');
            let _ = write_half.write_all(&frame).await;
            write_half
        });

        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .expect("the daemon answers an oversized frame")
            .expect("read the error frame");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            frame["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::INVALID_REQUEST,
            "{frame}"
        );
        assert_eq!(frame["error"]["data"]["reason"], "frame_too_large");
        assert!(frame["id"].is_null(), "{frame}");

        let mut rest = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut rest))
            .await
            .expect("the pipe closes after the error");
        assert!(
            is_closed_by_peer(&read),
            "the pipe closes after the error: {read:?} {rest}"
        );

        oversized_frame.abort();
        cancel.cancel();
        let _ = server.await;
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_connections_past_the_ceiling_get_a_diagnostic_and_are_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let pipe_name = socket_path(&ctx.config.read())
            .to_string_lossy()
            .into_owned();
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let server = zeroclaw_spawn::spawn!(async move {
            run_local_listener_with_limits(
                server_ctx,
                server_cancel,
                test_client_count(),
                None,
                LocalListenerLimits {
                    max_connections: 1,
                    write_timeout: LOCAL_PEER_WRITE_TIMEOUT,
                    initialize_timeout: LOCAL_INITIALIZE_TIMEOUT,
                    frame_read_timeout: LOCAL_FRAME_READ_TIMEOUT,
                },
            )
            .await
        });

        // The accept loop takes the first client's slot before it creates the
        // pipe instance the second client can open, so the second is past
        // the ceiling by the time it is accepted.
        let first = open_pipe_client(&pipe_name).await;
        let refused = open_pipe_client(&pipe_name).await;
        let mut refused = tokio::io::BufReader::new(refused);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), refused.read_line(&mut line))
            .await
            .expect("a refused client is told why")
            .expect("read the refusal");
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            frame["error"]["code"],
            zeroclaw_api::jsonrpc::error_codes::CONNECTION_LIMIT_REACHED,
            "{frame}"
        );
        assert_eq!(frame["error"]["data"]["limit"], 1);

        let mut rest = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), refused.read_line(&mut rest))
            .await
            .expect("the refused pipe closes");
        assert!(
            is_closed_by_peer(&read),
            "the refused pipe closes: {read:?} {rest}"
        );

        drop(first);
        cancel.cancel();
        let _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_closes_connection_and_joins_inflight_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let sock_path = ctx.config.read().data_dir.join("daemon.sock");
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let session_id = "inflight-local-prompt";
        insert_blocking_session(&ctx, session_id, Arc::clone(&started)).await;

        let server_cancel = cancel.clone();
        let server_ctx = Arc::clone(&ctx);
        let server_count = Arc::clone(&count);
        let server = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, server_count, None).await
        });
        wait_for_socket(&sock_path).await;

        let (mut reader, mut writer) = do_initialize(&sock_path).await;
        wait_for_client_count(&count, 1).await;
        writer
            .write_all(
                rpc_request(
                    Method::SessionPrompt,
                    &serde_json::json!({
                        "session_id": session_id,
                        "prompt": "remain in flight until the connection closes",
                    }),
                    2,
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("local prompt should reach the blocking provider");
        assert!(ctx.sessions.has_inflight_turn(session_id));

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("listener should drain the in-flight prompt before returning")
            .expect("listener task should not panic")
            .expect("listener should stop cleanly");

        assert_eq!(count.load(Ordering::Relaxed), 0);
        assert!(!ctx.sessions.has_inflight_turn(session_id));
        assert!(ctx.sessions.get_agent(session_id).await.is_some());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.expect("client read") == 0 {
                    break;
                }
                serde_json::from_str::<serde_json::Value>(line.trim())
                    .expect("shutdown may emit only complete final RPC frames");
            }
        })
        .await
        .expect("cancelled client should observe EOF");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_initialize_handshake() {
        use tokio::net::windows::named_pipe::ClientOptions;
        use tokio::time::{Duration, sleep};

        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let pipe_path = socket_path(&ctx.config.read());
        let cancel = CancellationToken::new();

        let server_cancel = cancel.clone();
        let server_ctx = ctx.clone();
        let handle = zeroclaw_spawn::spawn!(async move {
            run_local_listener(server_ctx, server_cancel, test_client_count(), None).await
        });

        // Poll-connect until the server creates its pending instance.
        let pipe_name = pipe_path.to_string_lossy().into_owned();
        let mut client = None;
        for _ in 0..50 {
            match ClientOptions::new().open(&pipe_name) {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(_) => sleep(Duration::from_millis(20)).await,
            }
        }
        let mut client = client.expect("named pipe never accepted a client");
        let (read_half, mut write_half) = tokio::io::split(&mut client);
        let mut reader = tokio::io::BufReader::new(read_half);

        let init_params = InitializeParams {
            protocol_version: 1,
            tui_id: None,
            tui_sig: None,
            env: Default::default(),
            client_capabilities: None,
            auth_token: None,
            auth_provider: None,
        };
        write_half
            .write_all(rpc_request(Method::Initialize, &init_params, 1).as_bytes())
            .await
            .unwrap();

        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert!(frame["error"].is_null(), "unexpected RPC error: {frame}");
        assert_eq!(frame["jsonrpc"], JSONRPC_VERSION);
        assert_eq!(frame["id"], 1);

        cancel.cancel();
        drop(write_half);
        drop(reader);
        drop(client);
        let _ = handle.await;
    }
}

#[cfg(test)]
mod accept_error_tests {
    use super::is_recoverable_accept_error;
    use std::io::{Error, ErrorKind};

    #[cfg(unix)]
    #[test]
    fn fd_exhaustion_accept_errors_are_recoverable() {
        // EMFILE/ENFILE must not terminate the daemon.
        assert!(is_recoverable_accept_error(&Error::from_raw_os_error(24))); // EMFILE
        assert!(is_recoverable_accept_error(&Error::from_raw_os_error(23))); // ENFILE
    }

    #[test]
    fn transient_kinds_recover_but_fatal_propagates() {
        assert!(is_recoverable_accept_error(&Error::from(
            ErrorKind::ConnectionAborted
        )));
        assert!(is_recoverable_accept_error(&Error::from(
            ErrorKind::Interrupted
        )));
        // A non-transient error is not swallowed (loop will propagate it).
        assert!(!is_recoverable_accept_error(&Error::from(
            ErrorKind::InvalidInput
        )));
    }
}

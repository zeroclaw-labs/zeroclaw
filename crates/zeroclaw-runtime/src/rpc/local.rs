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
    /// The daemon answered `initialize` but runs another version than this
    /// client. Nothing but `initialize` was sent, so the request itself did
    /// not reach the daemon.
    #[error("daemon version {daemon} does not match CLI {cli}")]
    VersionMismatch { daemon: String, cli: String },
    /// The endpoint answered, but its server does not run as the user of this
    /// process, so the credential the operator exported was not sent to it.
    #[error("the server at {path} does not run as this user; nothing secret was sent")]
    UntrustedServer { path: PathBuf },
    /// The endpoint answered, but the identity of its server could not be read
    /// (the process or its token could not be opened), so nothing secret was
    /// sent. Distinct from [`Self::UntrustedServer`]: the server may well be
    /// this user's, and the operator needs the cause to act on it.
    #[error(
        "could not confirm that the server at {path} runs as this user ({source}); nothing secret was sent"
    )]
    ServerNotIdentified {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("local daemon rejected the request ({code}): {message}")]
    Remote {
        code: i64,
        message: String,
        /// The error's structured `data`, when the daemon sent any.
        data: Option<serde_json::Value>,
    },
}

#[cfg(unix)]
type ClientStream = tokio::net::UnixStream;
#[cfg(windows)]
type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Decides whether the server on a stream may be sent a credential. An error
/// is "could not tell", which the caller treats as no. Production passes
/// [`server_runs_as_this_user`]; a test passes its own to reach the refusal.
type TrustCheck = fn(&ClientStream) -> std::io::Result<bool>;

/// Whether the process serving `stream` runs as the user of this process.
#[cfg(unix)]
fn server_runs_as_this_user(stream: &ClientStream) -> std::io::Result<bool> {
    // SAFETY: `geteuid` is a parameter-free process query with no pointer
    // arguments and no failure mode.
    let euid = unsafe { libc::geteuid() };
    Ok(stream.peer_cred()?.uid() == euid)
}

#[cfg(windows)]
fn server_runs_as_this_user(stream: &ClientStream) -> std::io::Result<bool> {
    server_identity::pipe_server_runs_as_this_user(stream)
}

/// The identity of a named pipe's server, read from the kernel and not from
/// anything the server says about itself.
#[cfg(windows)]
mod server_identity {
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows::Win32::Security::{
        GetLengthSid, GetTokenInformation, IsValidSid, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // Each fallible Win32 binding returns an HRESULT made by from_win32: decode
    // that saved code rather than consult a possibly changed last error.
    fn win32<T>(result: windows::core::Result<T>) -> io::Result<T> {
        result.map_err(|error| io::Error::from_raw_os_error(error.code().0 & 0xffff))
    }

    /// The `User` SID bytes of a token.
    fn token_user_sid(token: HANDLE) -> io::Result<Vec<u8>> {
        let mut bytes = 0;
        // SAFETY: the documented size query, with no output buffer.
        let probe = win32(unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut bytes) });
        if let Err(error) = probe
            && error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.0 as i32)
        {
            return Err(error);
        }
        if (bytes as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::other(
                "token returned an invalid user buffer size",
            ));
        }
        // `Vec<usize>` is aligned for TOKEN_USER on both supported Windows ABIs.
        let mut buffer = vec![0_usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let capacity = bytes;
        // SAFETY: the allocation covers `capacity` bytes and outlives the SID
        // read from it below.
        win32(unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                capacity,
                &mut bytes,
            )
        })?;
        if bytes > capacity || (bytes as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::other("token returned an invalid user buffer"));
        }
        // SAFETY: GetTokenInformation initialized a TOKEN_USER in `buffer`.
        let sid: PSID = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `sid` points into the initialized TOKEN_USER.
        if sid.0.is_null() || !unsafe { IsValidSid(sid) }.as_bool() {
            return Err(io::Error::other("token contains an invalid user SID"));
        }
        // SAFETY: the SID was just validated.
        let length = unsafe { GetLengthSid(sid) } as usize;
        // SAFETY: a valid SID is `GetLengthSid` bytes long and stays alive in
        // `buffer` for this copy.
        Ok(unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), length) }.to_vec())
    }

    fn process_token_user_sid(process: HANDLE) -> io::Result<Vec<u8>> {
        let mut token = HANDLE::default();
        // SAFETY: `process` is a valid process handle and `token` is writable.
        win32(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
        // SAFETY: OpenProcessToken returned an owned, valid handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        token_user_sid(HANDLE(token.as_raw_handle()))
    }

    pub fn pipe_server_runs_as_this_user(pipe: &impl AsRawHandle) -> io::Result<bool> {
        let mut server_pid = 0_u32;
        // SAFETY: the handle belongs to a connected pipe client and
        // `server_pid` is writable.
        win32(unsafe {
            GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut server_pid)
        })?;
        // SAFETY: a plain open by pid; the handle is owned below.
        let server =
            win32(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) })?;
        // SAFETY: OpenProcess returned an owned, valid handle.
        let server = unsafe { OwnedHandle::from_raw_handle(server.0) };
        let server_sid = process_token_user_sid(HANDLE(server.as_raw_handle()))?;
        // SAFETY: the pseudo handle of the current process is always valid.
        let own_sid = process_token_user_sid(unsafe { GetCurrentProcess() })?;
        Ok(server_sid == own_sid)
    }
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
        // `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`: the server may
        // learn who connects but cannot impersonate this user, so a process
        // that squatted the pipe name gets nothing from the connection itself.
        match ClientOptions::new()
            .security_qos_flags(0x0010_0000 | 0x0001_0000)
            .open(name.as_ref())
        {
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
                data: error.get("data").cloned(),
            });
        }
        return frame.get("result").cloned().ok_or_else(|| {
            LocalRpcCallError::Protocol(format!("{method} response omitted result"))
        });
    }
}

/// The explicit credential an operator exported for the daemon:
/// `ZEROCLAW_AUTH_TOKEN` (a pairing token, or an OIDC access token with
/// `ZEROCLAW_AUTH_PROVIDER` naming the provider, `native` when unset).
#[derive(Clone)]
struct OperatorCredential {
    token: String,
    provider: Option<String>,
}

impl OperatorCredential {
    fn from_env() -> Option<Self> {
        Self::from_values(
            std::env::var("ZEROCLAW_AUTH_TOKEN").ok(),
            std::env::var("ZEROCLAW_AUTH_PROVIDER").ok(),
        )
    }

    fn from_values(token: Option<String>, provider: Option<String>) -> Option<Self> {
        let token = token.filter(|value| !value.is_empty())?;
        Some(Self {
            token,
            provider: provider.filter(|value| !value.is_empty()),
        })
    }
}

/// The `initialize` parameters of an administrative call. With a credential
/// the handshake carries it; without one it is the handshake it always was.
fn initialize_params(credential: Option<&OperatorCredential>) -> serde_json::Value {
    let mut params = serde_json::json!({
        "protocol_version": super::dispatch::RPC_PROTOCOL_VERSION,
        "clientCapabilities": {},
    });
    if let Some(credential) = credential {
        params["auth_token"] = serde_json::Value::String(credential.token.clone());
        if let Some(provider) = credential.provider.as_ref() {
            params["auth_provider"] = serde_json::Value::String(provider.clone());
        }
    }
    params
}

/// Connect and complete `initialize`. Only the handshake is sent here, so a
/// failure from this function means the request itself never reached the
/// daemon.
async fn connect_initialized(
    path: &std::path::Path,
    credential: Option<&OperatorCredential>,
    verify_server: bool,
    trusted: TrustCheck,
) -> std::result::Result<BufReader<ClientStream>, LocalRpcCallError> {
    let stream = connect_client(path)
        .await
        .map_err(|source| LocalRpcCallError::Unavailable {
            path: path.to_path_buf(),
            source,
        })?;
    // A secret goes only to a server that runs as this user: the credential of
    // the retry and the one-time code of a resume. The endpoint name is
    // predictable and, until the daemon holds it, anyone can create it:
    // without this a local process could answer the first handshake with
    // AUTH_REQUIRED and collect the token the retry then sends. A call that
    // sends no secret is not checked, so it still reaches a daemon that runs
    // under another account.
    if verify_server {
        match trusted(&stream) {
            Ok(true) => {}
            Ok(false) => {
                return Err(LocalRpcCallError::UntrustedServer {
                    path: path.to_path_buf(),
                });
            }
            Err(source) => {
                return Err(LocalRpcCallError::ServerNotIdentified {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    let mut stream = BufReader::new(stream);
    let initialize = request_response(
        &mut stream,
        "cli-initialize",
        "initialize",
        initialize_params(credential),
    )
    .await?;
    let server_version = initialize
        .get("server_version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            LocalRpcCallError::Protocol("initialize response omitted server_version".to_string())
        })?;
    if server_version != env!("CARGO_PKG_VERSION") {
        return Err(LocalRpcCallError::VersionMismatch {
            daemon: server_version.to_string(),
            cli: env!("CARGO_PKG_VERSION").to_string(),
        });
    }
    Ok(stream)
}

/// Call one administrative method on the daemon owning `config`.
///
/// The handshake is first made as it always was, on the strength of the
/// transport (the peer's uid on a Unix socket). A daemon that answers
/// `AUTH_REQUIRED` has a local user roster and no transport credential for
/// this peer, which is every connection on a Windows named pipe: if the
/// operator exported `ZEROCLAW_AUTH_TOKEN`, the handshake is repeated once
/// presenting it. It is not sent first, because an explicit credential wins
/// over the transport one and a token exported for another daemon would turn
/// a connection the transport admits into a refusal. The authorization after
/// the handshake is unchanged: the principal still needs the method's grants
/// and the local transport.
pub async fn call_local(
    config: &Config,
    method: &str,
    params: serde_json::Value,
) -> std::result::Result<serde_json::Value, LocalRpcCallError> {
    call_endpoint(
        &socket_path(config),
        method,
        params,
        OperatorCredential::from_env(),
        server_runs_as_this_user,
    )
    .await
}

/// [`call_local`] against an endpoint, with the credential and the trust
/// check given. The credential is used only after a credential-less handshake
/// was refused with AUTH_REQUIRED, and only if `trusted` accepts the server.
async fn call_endpoint(
    path: &std::path::Path,
    method: &str,
    params: serde_json::Value,
    credential: Option<OperatorCredential>,
    trusted: TrustCheck,
) -> std::result::Result<serde_json::Value, LocalRpcCallError> {
    // Secrets in the request itself: the one-time code of a resume.
    let otp_present = params.get("otp").is_some_and(|code| !code.is_null());
    let mut stream = match connect_initialized(path, None, otp_present, trusted).await {
        Ok(stream) => stream,
        Err(refused @ LocalRpcCallError::Remote { code, .. })
            if code == i64::from(zeroclaw_api::jsonrpc::error_codes::AUTH_REQUIRED) =>
        {
            match credential {
                Some(credential) => {
                    connect_initialized(path, Some(&credential), true, trusted).await?
                }
                None => return Err(refused),
            }
        }
        Err(other) => return Err(other),
    };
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
    #[cfg(unix)]
    mod credential_flow {
        use super::super::*;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        struct FakeDaemon {
            _dir: tempfile::TempDir,
            path: std::path::PathBuf,
            /// A handshake or request carried an `auth_token` or an `otp`.
            saw_secret: Arc<AtomicBool>,
            /// Requests other than `initialize`.
            requests: Arc<AtomicUsize>,
        }

        /// A daemon that refuses the credential-less handshake (or admits it,
        /// when `admits_without_token`) and records what it was sent.
        fn serve_fake_daemon(admits_without_token: bool) -> FakeDaemon {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("d.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let saw_secret = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(AtomicUsize::new(0));
            let (seen, counted) = (Arc::clone(&saw_secret), Arc::clone(&requests));
            zeroclaw_spawn::spawn!(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let mut reader = tokio::io::BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let request: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                        let has_token = request["params"].get("auth_token").is_some();
                        let has_otp = request["params"]
                            .get("otp")
                            .is_some_and(|code| !code.is_null());
                        if has_token || has_otp {
                            seen.store(true, Ordering::SeqCst);
                        }
                        let initialize = request["method"] == "initialize";
                        if !initialize {
                            counted.fetch_add(1, Ordering::SeqCst);
                        }
                        let response = if initialize && !has_token && !admits_without_token {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": request["id"],
                                "error": {
                                    "code": zeroclaw_api::jsonrpc::error_codes::AUTH_REQUIRED,
                                    "message": "a local roster is configured",
                                },
                            })
                        } else if initialize {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": request["id"],
                                "result": {"server_version": env!("CARGO_PKG_VERSION")},
                            })
                        } else {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": request["id"],
                                "result": {"ok": true},
                            })
                        };
                        let mut encoded = serde_json::to_vec(&response).unwrap();
                        encoded.push(b'\n');
                        if reader.get_mut().write_all(&encoded).await.is_err() {
                            break;
                        }
                    }
                }
            });
            FakeDaemon {
                _dir: dir,
                path,
                saw_secret,
                requests,
            }
        }

        fn credential() -> Option<OperatorCredential> {
            OperatorCredential::from_values(Some("zc_secret".into()), None)
        }

        fn trust(_: &ClientStream) -> std::io::Result<bool> {
            Ok(true)
        }

        fn distrust(_: &ClientStream) -> std::io::Result<bool> {
            Ok(false)
        }

        fn cannot_tell(_: &ClientStream) -> std::io::Result<bool> {
            Err(std::io::Error::other("could not identify the server"))
        }

        fn status(
            daemon: &FakeDaemon,
            credential: Option<OperatorCredential>,
            trusted: TrustCheck,
        ) -> impl std::future::Future<
            Output = std::result::Result<serde_json::Value, LocalRpcCallError>,
        > + '_ {
            call_endpoint(
                &daemon.path,
                "estop/status",
                serde_json::json!({}),
                credential,
                trusted,
            )
        }

        /// Control: a trusted server that refused the first handshake gets the
        /// token on the second, and the request goes through exactly once.
        #[tokio::test]
        async fn a_trusted_server_that_refused_the_first_handshake_receives_the_token() {
            let daemon = serve_fake_daemon(false);
            let result = status(&daemon, credential(), trust)
                .await
                .expect("the retry with the token is admitted");
            assert_eq!(result["ok"], true);
            assert!(daemon.saw_secret.load(Ordering::SeqCst));
            assert_eq!(
                daemon.requests.load(Ordering::SeqCst),
                1,
                "the request is sent once, after the handshake that was admitted"
            );
        }

        /// The negative path: a server that does not run as this user answers
        /// AUTH_REQUIRED, and the token is never sent to it.
        #[tokio::test]
        async fn a_server_that_is_not_this_users_never_receives_the_token() {
            let daemon = serve_fake_daemon(false);
            let error = status(&daemon, credential(), distrust)
                .await
                .expect_err("an untrusted server is refused");
            assert!(
                matches!(error, LocalRpcCallError::UntrustedServer { .. }),
                "{error:?}"
            );
            assert!(
                !daemon.saw_secret.load(Ordering::SeqCst),
                "the credential reached an untrusted server"
            );
            assert_eq!(daemon.requests.load(Ordering::SeqCst), 0);
        }

        /// When the server cannot be identified the token is not sent either,
        /// and the error is not the one for a server that is someone else's: it
        /// names the cause.
        #[tokio::test]
        async fn a_server_that_cannot_be_identified_never_receives_the_token() {
            let daemon = serve_fake_daemon(false);
            let error = status(&daemon, credential(), cannot_tell)
                .await
                .expect_err("an unidentified server is refused");
            assert!(
                matches!(&error, LocalRpcCallError::ServerNotIdentified { source, .. }
                    if source.to_string().contains("could not identify")),
                "{error:?}"
            );
            assert!(!daemon.saw_secret.load(Ordering::SeqCst));
        }

        /// The token is not sent first: a server that admits the credential-less
        /// handshake never sees it, even from a client with one exported.
        #[tokio::test]
        async fn the_token_is_not_sent_when_the_first_handshake_is_admitted() {
            let daemon = serve_fake_daemon(true);
            status(&daemon, credential(), trust)
                .await
                .expect("admitted without a credential");
            assert!(
                !daemon.saw_secret.load(Ordering::SeqCst),
                "an admitted connection must not be sent the exported token"
            );
        }

        /// Without an exported credential the refusal is returned as it is.
        #[tokio::test]
        async fn a_refusal_without_an_exported_credential_is_returned() {
            let daemon = serve_fake_daemon(false);
            let error = status(&daemon, None, trust).await.expect_err("refused");
            assert!(
                matches!(
                    error,
                    LocalRpcCallError::Remote { code, .. }
                        if code == i64::from(zeroclaw_api::jsonrpc::error_codes::AUTH_REQUIRED)
                ),
                "{error:?}"
            );
            assert!(!daemon.saw_secret.load(Ordering::SeqCst));
        }

        /// The one-time code of a resume is a secret too: it goes only to a
        /// server that runs as this user, even when no token is involved.
        #[tokio::test]
        async fn an_otp_is_not_sent_to_a_server_that_is_not_this_users() {
            let daemon = serve_fake_daemon(true);
            let error = call_endpoint(
                &daemon.path,
                "estop/resume",
                serde_json::json!({"kill_all": true, "otp": "123456"}),
                None,
                distrust,
            )
            .await
            .expect_err("an untrusted server must not get the code");
            assert!(
                matches!(error, LocalRpcCallError::UntrustedServer { .. }),
                "{error:?}"
            );
            assert!(
                !daemon.saw_secret.load(Ordering::SeqCst),
                "the one-time code reached an untrusted server"
            );
        }

        /// Control for the test above: a trusted server does get the code.
        #[tokio::test]
        async fn an_otp_reaches_a_server_that_is_this_users() {
            let daemon = serve_fake_daemon(true);
            call_endpoint(
                &daemon.path,
                "estop/resume",
                serde_json::json!({"kill_all": true, "otp": "123456"}),
                None,
                trust,
            )
            .await
            .expect("a trusted server is sent the request");
            assert!(daemon.saw_secret.load(Ordering::SeqCst));
        }

        /// A call that carries no secret is not held to the check, so a daemon
        /// that runs under another account is still reachable for `status`.
        #[tokio::test]
        async fn a_call_with_no_secret_does_not_need_the_server_to_be_this_users() {
            let daemon = serve_fake_daemon(true);
            status(&daemon, None, distrust)
                .await
                .expect("nothing secret is sent, so the check does not apply");
            assert!(!daemon.saw_secret.load(Ordering::SeqCst));
        }
    }

    /// A server in this very process runs as this user. The negative case
    /// (another user's server) cannot be built without a second account: the
    /// tests of `call_endpoint` above cover what the caller does with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_that_runs_as_this_user_is_trusted_with_a_credential() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
        assert!(server_runs_as_this_user(&client).unwrap());
    }

    #[test]
    fn the_handshake_carries_no_credential_unless_the_operator_exported_one() {
        let bare = initialize_params(None);
        assert!(bare.get("auth_token").is_none() && bare.get("auth_provider").is_none());

        let native = OperatorCredential::from_values(Some("zc_tok".into()), None).unwrap();
        let params = initialize_params(Some(&native));
        assert_eq!(params["auth_token"], "zc_tok");
        assert!(
            params.get("auth_provider").is_none(),
            "an unset provider means the native one"
        );

        let oidc =
            OperatorCredential::from_values(Some("at".into()), Some("oidc.corp".into())).unwrap();
        let params = initialize_params(Some(&oidc));
        assert_eq!(params["auth_token"], "at");
        assert_eq!(params["auth_provider"], "oidc.corp");
    }

    #[test]
    fn an_empty_exported_credential_is_no_credential() {
        assert!(OperatorCredential::from_values(None, Some("oidc.corp".into())).is_none());
        assert!(OperatorCredential::from_values(Some(String::new()), None).is_none());
        let credential =
            OperatorCredential::from_values(Some("zc_tok".into()), Some(String::new())).unwrap();
        assert!(credential.provider.is_none());
    }

    use super::*;
    use crate::rpc::dispatch::Method;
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

    /// A daemon of another version answers `initialize` and then must hear
    /// nothing: the client reports the mismatch as its own error, and the
    /// request itself is never sent.
    #[cfg(unix)]
    #[tokio::test]
    async fn call_local_reports_a_version_mismatch_without_sending_the_request() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: tmp.path().to_path_buf(),
            ..Config::default()
        };
        let listener = tokio::net::UnixListener::bind(socket_path(&config)).unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut initialize = String::new();
            reader.read_line(&mut initialize).await.unwrap();
            let reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "cli-initialize",
                "result": { "server_version": "0.0.0-other" },
            });
            reader
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            // The client hangs up after the mismatch; anything it sent before
            // that would show up here.
            let mut after = String::new();
            reader.read_line(&mut after).await.unwrap();
            after
        });

        let error = call_local(&config, "estop/engage", serde_json::json!({}))
            .await
            .expect_err("a daemon of another version must be refused");
        match &error {
            LocalRpcCallError::VersionMismatch { daemon, cli } => {
                assert_eq!(daemon, "0.0.0-other");
                assert_eq!(cli, env!("CARGO_PKG_VERSION"));
            }
            other => panic!("expected VersionMismatch, got {other:?}"),
        }
        let after = server.await.unwrap();
        assert!(
            after.is_empty(),
            "no request may follow the mismatch, got {after:?}"
        );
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

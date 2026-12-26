//! The reconnect/resumption session driver and the crate's public API.
//!
//! [`Session`] owns exactly one thing: the *connection lifecycle*. It connects,
//! sends `setup`, drives the transport, parses server frames into [`Event`]s,
//! remembers the session-resumption handle, and — on a resumable close —
//! reconnects with backoff and transparently resumes.
//!
//! The lifecycle runs in an **internal `tokio::spawn`ed task** that owns the
//! transport and the reconnect/backoff loop. The public API is therefore
//! *cancel-safe*: [`Session::recv_event`] is a plain `mpsc` receive (the
//! reconnect loop lives in the task, never in the caller's `select!`, so a
//! caller that races `recv_event` against other futures can never cancel a
//! reconnect mid-flight), and the `send_*` methods enqueue a command to the task
//! over a channel (they take `&self`). This is the fix for the reconnect
//! *starvation* that a caller-driven `next_event` racing a ~20 ms audio arm
//! would cause: every audio frame used to cancel the backoff sleep so the
//! reconnect never completed. Now the task drains (and discards) audio commands
//! while it is reconnecting, and the backoff runs to completion regardless of
//! caller traffic.
//!
//! It deliberately does **not** own call semantics: the greeting timer, energy
//! VAD, audio-forwarding decisions, RESUME_CUE/GREET_CUE wording, the uplink
//! drain, or `end_call` handling. Those live in the caller (kutsu), built on
//! top of this API — the caller reacts to `SessionOpened { is_reconnect, resumed }`
//! and decides what to send via [`Session::send_audio`] /
//! [`Session::send_client_text`] / [`Session::send_tool_response`].
//!
//! The reconnect/backoff policy is ported from kutsu's original `gemini_live`:
//! backoff 0.3s → ×2 → max 5s; the stored resumption handle is dropped as stale
//! after `HANDLE_DROP_AFTER` consecutive failed connects; and the *initial*
//! connect applies the same bounded backoff+retry so a transient blip during the
//! SIP ring never kills the call.

use std::collections::VecDeque;
use std::future::Future;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::transport::{ProxyConfig, Transport, TransportError, WsTransport};
use crate::types::{AffectLabel, CloseReason, Model, Role, ServerEvent, SetupConfig};
use crate::wire;

/// Drop the stored resumption handle after this many consecutive failed
/// connects (kutsu's `ReconnectState::new(4)`).
const HANDLE_DROP_AFTER: u32 = 4;

/// Bounded capacity of the outbound command channel (audio/client-text/tool
/// responses). Mirrors the old uplink channel depth. Once this many commands
/// are queued, `send_client_text` parks until the driver drains one — a wait
/// that happens before any receipt exists to time out, so a caller's delivery
/// budget has to start before the enqueue, not after it.
const CMD_CAPACITY: usize = 64;

/// Bounded capacity of the inbound event channel.
const EVENT_CAPACITY: usize = 256;

/// How long the driver keeps writing a departed caller's queue before it stops
/// and closes the connection. The driver task is detached and never aborted,
/// so an unbounded write on a backpressured socket would leak the task and its
/// connection for the life of the process — one per call on a bad link. Short
/// on purpose: the queue it has left is an acknowledgement or two, and a socket
/// that cannot take those in this long is not going to.
const CALLER_GONE_DRAIN: Duration = Duration::from_secs(2);

/// How long one transport write may take before the driver stops waiting on it.
///
/// The live loop writes from inside its `select!` handler, so while a write is
/// parked the driver polls nothing else: it cannot see the caller leave, and
/// `CALLER_GONE_DRAIN` never gets a chance to bound anything. A detached task
/// stuck there holds its connection for the life of the process, one per call
/// on a socket that stops draining.
///
/// Past this the attempt ends like any send error, which reopens a live call
/// transparently and lets a hung-up one exit. Far above a healthy frame
/// (milliseconds, and the diag already warns at 40 ms) and far below forever.
const WRITE_BUDGET: Duration = Duration::from_secs(5);

/// Bound each connection attempt (including a proxy CONNECT) and the wait
/// for the provider to acknowledge setup. Neither can rely on socket traffic.
const CONNECT_BUDGET: Duration = Duration::from_secs(30);
const SETUP_BUDGET: Duration = Duration::from_secs(15);

/// A produced-on-demand transport factory: each call establishes a *fresh*
/// connection (a new [`WsTransport`] in production; a scripted double in
/// tests). Used by the reconnect loop; the initial connection is established
/// eagerly by [`Session::connect`].
pub type Reconnector<T> =
    Box<dyn FnMut() -> Pin<Box<dyn Future<Output = Result<T, SessionError>> + Send>> + Send>;

/// Everything the crate needs to open (and reopen) one Gemini Live session.
/// `setup` is assembled by the caller (kutsu builds the prompt/scenario); the
/// crate only serializes and sends it.
pub struct ClientConfig {
    pub model: Model,
    pub api_key: String,
    pub proxy: Option<ProxyConfig>,
    /// The caller-assembled setup. Its `resume_handle` seeds the first connect;
    /// thereafter the crate replaces it with the latest server-issued handle.
    pub setup: SetupConfig,
    /// Give up (terminal [`Event::SessionClosed`], or an `Err` from
    /// [`Session::connect`] on the *initial* connect) after this many
    /// consecutive *non-progressing* attempts (a failed connect, or a connect
    /// that closes before `setupComplete`). `None` (the default and the match
    /// for kutsu) is unbounded: the crate reconnects forever, bounded only by
    /// the caller's own call-level hangup/time-cap. This is safe from
    /// busy-looping because the backoff caps at 5s.
    pub max_reconnect_attempts: Option<u32>,
}

/// One event on the unified session stream. `SessionOpened`/`SessionClosed`
/// bracket the lifecycle; the rest mirror parsed server activity. The
/// resumption handle is intentionally absent — it is managed internally and
/// never surfaced.
#[derive(Clone, Debug)]
pub enum Event {
    /// The server acknowledged `setup` with `setupComplete`. `is_reconnect` is
    /// `false` for the very first open, `true` for every transparent resume —
    /// the caller's cue to drain stale uplink / send a resume cue. `resumed`
    /// says whether that reopen re-sent `setup` carrying a stored resumption
    /// handle: `true` means context was preserved server-side (the model can
    /// restore it itself), `false` means the reopen was fresh and context was
    /// lost. The first open is always `is_reconnect: false, resumed: false`.
    SessionOpened {
        is_reconnect: bool,
        resumed: bool,
    },
    /// Terminal: reconnection was exhausted or the close is unrecoverable. The
    /// stream ends after this (`recv_event` returns `None` thereafter).
    SessionClosed {
        reason: CloseReason,
    },
    /// 24 kHz PCM16 output audio.
    OutputAudio(Vec<i16>),
    Transcript {
        role: Role,
        text: String,
        final_: bool,
    },
    Affect {
        role: Role,
        label: AffectLabel,
    },
    Interrupted,
    TurnComplete,
    /// A tool/function call. The crate does not special-case `end_call`; the
    /// caller decides its semantics and acks via [`Session::send_tool_response`].
    ToolCall {
        name: String,
        id: String,
        args: serde_json::Value,
    },
}

/// An error from establishing or driving a [`Session`].
#[derive(Debug)]
pub enum SessionError {
    Transport(TransportError),
    /// The session's driver task has terminated (a terminal close, or the
    /// session was dropped); a `send_*` after that point returns this.
    Closed,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Transport(e) => write!(f, "transport: {e}"),
            SessionError::Closed => write!(f, "session closed"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<TransportError> for SessionError {
    fn from(e: TransportError) -> Self {
        SessionError::Transport(e)
    }
}

/// What the driver did with one non-audio control after taking it off the
/// queue. Audio has no outcome: it is stale within milliseconds and is lossy
/// by design.
///
/// Enqueuing says nothing about delivery — the driver may still be
/// reconnecting, and the command it holds can be written, dropped with the
/// dead connection, or refused by the transport. Reporting which of the three
/// happened is what lets a caller tell a delivered reply from a lost one
/// instead of assuming the queue spoke for the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlOutcome {
    /// Handed to the transport, which accepted it.
    Written,
    /// Dropped without a write: the connection died while it was queued.
    /// The control never reached the model; retrying it is the caller's call.
    Discarded,
    /// The transport refused the write. Carries the transport's own message.
    Failed(String),
    /// The write was claimed and attempted, and the driver stopped before it
    /// reported back. A sink that parked on a full write buffer may never have
    /// taken the frame at all, and nothing the transport exposes can tell that
    /// apart from a frame already on its way — so this is the same answer
    /// [`Expiry::InFlight`] gives a caller that stops waiting on a write in
    /// progress: unknown, and specifically neither a loss to report nor a
    /// delivery to claim.
    Unknown,
}

/// What [`ControlReceipt::expire`] found when the caller stopped waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expiry {
    /// The driver had not started the write and now never will: the control
    /// is definitely undelivered, and a later reconnect cannot revive it.
    Unwritten,
    /// The transport write had already begun. Whether it lands is up to the
    /// socket and no longer observable through this receipt: the outcome is
    /// unknown, not a confirmed loss.
    InFlight,
    /// The driver decided between the caller's last look and this call.
    Decided(ControlOutcome),
}

/// Who reached an enqueued control first: the driver (it started the write)
/// or the caller (it stopped waiting). Shared between the queued [`Command`]
/// and its [`ControlReceipt`], so a receipt the caller expires is never
/// written afterwards and a write the driver started is never reported as
/// skipped.
const CONTROL_PENDING: u8 = 0;
const CONTROL_WRITING: u8 = 1;
const CONTROL_EXPIRED: u8 = 2;

/// The driver's half of one control's receipt: where the verdict goes, and
/// the claim it must win before writing.
struct Ack {
    verdict: Option<oneshot::Sender<ControlOutcome>>,
    state: Arc<AtomicU8>,
}

impl Ack {
    /// Claim the control for writing. `false` means the caller expired it
    /// first; the driver must not write it.
    fn begin_write(&self) -> bool {
        self.state
            .compare_exchange(
                CONTROL_PENDING,
                CONTROL_WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// Every receipt gets exactly one verdict, and the type is what guarantees it.
///
/// A driver that stops between claiming a control and reporting its write — a
/// cancelled write future, a task that ends mid-send — would otherwise drop
/// the verdict channel, and the caller reads a dropped channel as
/// [`SessionError::Closed`]: a receipt with no verdict at all, which the
/// caller then has to guess at. For an attempted write that guess is wrong in
/// both directions: reported as lost when it may have landed, or as delivered
/// when it may not have.
///
/// `Discarded` on an expired control is unobservable rather than contradictory:
/// the state can only read `CONTROL_EXPIRED` once the [`ControlReceipt`] is
/// gone, because [`ControlReceipt::expire`] consumes it and its `Drop` is the
/// only other writer of that state — so the caller already holds its
/// [`Expiry`] answer and nothing is listening for this one.
impl Drop for Ack {
    fn drop(&mut self) {
        if let Some(verdict) = self.verdict.take() {
            let unreported = match self.state.load(Ordering::Acquire) {
                // Claimed for writing, and no verdict followed: the frame may
                // or may not have reached the model.
                CONTROL_WRITING => ControlOutcome::Unknown,
                // Never claimed, so never written.
                _ => ControlOutcome::Discarded,
            };
            let _ = verdict.send(unreported);
        }
    }
}

/// The outcome channel for one enqueued control.
///
/// Enqueue and outcome are separate so an event loop can keep pumping while a
/// control is in flight: block on [`Self::outcome`] where blocking is safe,
/// poll [`Self::try_outcome`] from inside a `select!` loop, and
/// [`Self::expire`] what the caller will no longer wait for, so a control
/// given up on is never written behind the caller's back.
pub struct ControlReceipt {
    verdict: oneshot::Receiver<ControlOutcome>,
    state: Arc<AtomicU8>,
}

impl ControlReceipt {
    fn pair() -> (Ack, Self) {
        let (tx, rx) = oneshot::channel();
        let state = Arc::new(AtomicU8::new(CONTROL_PENDING));
        (
            Ack {
                verdict: Some(tx),
                state: Arc::clone(&state),
            },
            Self { verdict: rx, state },
        )
    }

    /// Wait for the driver's verdict. One always arrives: `Ack`'s own `Drop`
    /// answers for a driver that stopped before reporting, so
    /// [`SessionError::Closed`] here is the unreachable fallback rather than
    /// the hangup case — that one resolves to [`ControlOutcome::Discarded`] or
    /// [`ControlOutcome::Unknown`] on its merits.
    ///
    /// Takes the receipt by value but borrows the channel: moving the
    /// receiver out would conflict with this type's `Drop`, and the drop is
    /// what withdraws a control whose caller went away.
    pub async fn outcome(mut self) -> Result<ControlOutcome, SessionError> {
        self.wait().await
    }

    /// Wait for the verdict without consuming the receipt, for a loop that
    /// holds several receipts and wants to wake on the oldest one. The value
    /// is delivered once: after this resolves, [`Self::try_outcome`] reports
    /// the receiver as closed.
    pub async fn wait(&mut self) -> Result<ControlOutcome, SessionError> {
        (&mut self.verdict).await.map_err(|_| SessionError::Closed)
    }

    /// Non-blocking peek for callers that cannot await here. `None` means the
    /// driver has not decided yet.
    pub fn try_outcome(&mut self) -> Option<Result<ControlOutcome, SessionError>> {
        match self.verdict.try_recv() {
            Ok(outcome) => Some(Ok(outcome)),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(SessionError::Closed)),
        }
    }

    /// Stop waiting. A control the driver has not started writing is
    /// withdrawn: it stays in the queue but the driver skips it, so a reply
    /// the caller has already replaced cannot be delivered later. A write
    /// already in flight cannot be withdrawn; the caller learns that it is
    /// in flight rather than being told it failed.
    pub fn expire(mut self) -> Expiry {
        if self
            .state
            .compare_exchange(
                CONTROL_PENDING,
                CONTROL_EXPIRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            return Expiry::Unwritten;
        }
        match self.verdict.try_recv() {
            Ok(outcome) => Expiry::Decided(outcome),
            Err(_) => Expiry::InFlight,
        }
    }
}

/// Dropping a receipt withdraws its control, exactly as [`Self::expire`]
/// does, only without a report: a receipt goes away when nobody is waiting
/// for the outcome any more — a cancelled `send`, a task aborted during
/// shutdown — and a control no caller is waiting for must not be spoken once
/// the driver catches up. Without this, cancellation left the queued command
/// claimable and the driver could write it after a reconnect, which is the
/// one case [`Self::expire`] cannot cover: an expiring caller is still there
/// to call it, a cancelled one is not.
///
/// A write already handed to the transport is past withdrawing and is left
/// alone, so dropping a receipt never turns a possible delivery into a
/// claimed loss. Observation is unaffected: the verdict channel is only read
/// by the receipt's own methods.
///
/// One case takes the claim for a control that is no longer queued: a command
/// discarded with a dead connection reports `Discarded` without claiming it,
/// so a receipt read and then dropped still marks it withdrawn. That is
/// harmless — the driver's half went with the connection and nothing reads the
/// claim again — and it keeps the drop free of a verdict-dependent branch.
impl Drop for ControlReceipt {
    fn drop(&mut self) {
        let _ = self.state.compare_exchange(
            CONTROL_PENDING,
            CONTROL_EXPIRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// How the just-ended attempt terminated — drives the reconnect bookkeeping.
/// `Resumable` (goAway / send / protocol error) is always a failure;
/// `RemoteClose` (a clean WS close or a dropped stream) is a success only if the
/// attempt made real progress.
#[derive(Clone, Copy)]
enum EndKind {
    Resumable,
    RemoteClose,
}

/// An outbound request from the caller to the driver task. The task performs the
/// actual transport write (byte-identical to the old inline builders).
enum Command {
    Audio(Vec<i16>),
    /// Non-audio controls carry the channel the driver reports their
    /// [`ControlOutcome`] on, so "accepted into the queue" never passes for
    /// "written to the wire".
    ClientText(String, Ack),
    ToolResponse(String, Ack),
}

/// Tell the enqueuing caller what became of one control. A dropped receiver
/// (caller gone) is not an error here.
fn report(outcome: ControlOutcome, mut ack: Ack) {
    if let Some(verdict) = ack.verdict.take() {
        let _ = verdict.send(outcome);
    }
}

/// Report a control the driver is about to drop without writing it. Silence
/// here is what let a settled reply vanish while `send()` had already told its
/// caller the reply was accepted.
fn discard(cmd: Command) {
    match cmd {
        Command::Audio(_) => {}
        Command::ClientText(_, ack) | Command::ToolResponse(_, ack) => {
            report(ControlOutcome::Discarded, ack);
        }
    }
}

/// The public session handle: a cancel-safe event stream + an enqueue-only
/// command channel to the internal driver task. Dropping it closes both
/// channels; the task then drains any already-queued commands (e.g. a final
/// `end_call` ack) and exits on its own, dropping the transport (which closes
/// the WS). It is intentionally NOT aborted on drop, so that last enqueued ack
/// is still delivered before teardown.
pub struct Session {
    cmd_tx: mpsc::Sender<Command>,
    events: mpsc::Receiver<Event>,
}

impl Session {
    /// Connect (first open) with bounded backoff+retry, then spawn the driver
    /// task. Commands stay queued until the provider acknowledges setup.
    /// A rejected setup can yield `SessionClosed` without a preceding open.
    ///
    /// The *initial* connect is retried with the same backoff as reconnects, so
    /// a transient network blip (e.g. during the SIP ring) does not kill the
    /// call. It only returns `Err` when `max_reconnect_attempts` is `Some(n)`
    /// and that budget is exhausted; with `None` it retries until the socket
    /// opens (the caller's own task/time-cap bounds it).
    pub async fn connect(cfg: ClientConfig) -> Result<Self, SessionError> {
        let model = cfg.model;
        // The reconnect factory re-establishes a fresh WS each time, cloning the
        // auth/proxy config (the endpoint + key are fixed for the session).
        let mut reconnect: Reconnector<WsTransport> = {
            let api_key = cfg.api_key.clone();
            let proxy = cfg.proxy.clone();
            Box::new(move || {
                let api_key = api_key.clone();
                let proxy = proxy.clone();
                Box::pin(async move {
                    WsTransport::connect(model, &api_key, proxy.as_ref())
                        .await
                        .map_err(SessionError::from)
                })
            })
        };

        let mut backoff = Backoff::new(300, 5000);
        let mut rstate = ReconnectState::new(HANDLE_DROP_AFTER);
        let mut handle = cfg.setup.resume_handle.clone();

        // Initial connect with the same bounded backoff+retry as reconnects.
        let transport = loop {
            match connect_attempt(&mut reconnect).await {
                Ok(t) => break t,
                Err(e) => {
                    if note_failure(&mut rstate, &cfg, &mut handle) {
                        return Err(e);
                    }
                    tokio::time::sleep(backoff.next_delay()).await;
                }
            }
        };

        Ok(Self::spawn(
            cfg, transport, reconnect, handle, backoff, rstate,
        ))
    }

    /// Construct a session over an already-established transport plus a
    /// reconnect factory. Public but hidden: production goes through
    /// [`Session::connect`]; this exists so tests (and kutsu's tests) can
    /// inject a scripted transport.
    #[doc(hidden)]
    pub async fn connect_with_transport<T: Transport + 'static>(
        cfg: ClientConfig,
        transport: T,
        reconnect: Reconnector<T>,
    ) -> Result<Self, SessionError> {
        let handle = cfg.setup.resume_handle.clone();
        let backoff = Backoff::new(300, 5000);
        let rstate = ReconnectState::new(HANDLE_DROP_AFTER);
        Ok(Self::spawn(
            cfg, transport, reconnect, handle, backoff, rstate,
        ))
    }

    /// Wire up the channels and spawn the driver task.
    fn spawn<T: Transport + 'static>(
        cfg: ClientConfig,
        transport: T,
        reconnect: Reconnector<T>,
        handle: Option<String>,
        backoff: Backoff,
        rstate: ReconnectState,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(CMD_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel::<Event>(EVENT_CAPACITY);
        // Detached: the task self-terminates when the caller drops the Session
        // (its `cmd_rx`/`events` close), after draining queued commands.
        tokio::spawn(driver_task(
            transport, cfg, reconnect, handle, backoff, rstate, cmd_rx, event_tx,
        ));
        Session {
            cmd_tx,
            events: event_rx,
        }
    }

    /// The unified event stream across reconnects. Cancel-safe: it is a plain
    /// `mpsc` receive, so racing it in a `select!` never disturbs the reconnect
    /// loop (which runs in the driver task). Returns `None` once the task ends
    /// (after a terminal [`Event::SessionClosed`], or once the session is
    /// dropped).
    pub async fn recv_event(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// Send one uplink audio frame (PCM16 @ 16 kHz). Enqueues to the driver task
    /// (`&self`); the task writes the byte-identical `realtime_input` frame. If
    /// the task is reconnecting the frame is dropped there (never blocks the
    /// caller). Returns `Err(SessionError::Closed)` once the task has ended.
    pub async fn send_audio(&self, pcm16_16k: &[i16]) -> Result<(), SessionError> {
        self.cmd_tx
            .send(Command::Audio(pcm16_16k.to_vec()))
            .await
            .map_err(|_| SessionError::Closed)
    }

    /// Send a client text turn (kutsu uses this for GREET_CUE / RESUME_CUE).
    ///
    /// Returns once the control is queued; the returned [`ControlReceipt`]
    /// says whether the driver later wrote, dropped, or failed it. An error
    /// here means the queue itself is gone (the driver has ended).
    pub async fn send_client_text(&self, text: &str) -> Result<ControlReceipt, SessionError> {
        let (ack, receipt) = ControlReceipt::pair();
        self.cmd_tx
            .send(Command::ClientText(text.to_string(), ack))
            .await
            .map_err(|_| SessionError::Closed)?;
        Ok(receipt)
    }

    /// Acknowledge a tool call by id (kutsu owns the tool's semantics).
    /// Carries the same delivery receipt as [`Self::send_client_text`]: an
    /// acknowledgement the driver never writes is a model turn left waiting.
    pub async fn send_tool_response(&self, call_id: &str) -> Result<ControlReceipt, SessionError> {
        let (ack, receipt) = ControlReceipt::pair();
        self.cmd_tx
            .send(Command::ToolResponse(call_id.to_string(), ack))
            .await
            .map_err(|_| SessionError::Closed)?;
        Ok(receipt)
    }

    /// A cloneable, `&self`-only handle for enqueuing client-text turns,
    /// detached from the event-receiving half of this session. `recv_event`
    /// needs `&mut self` and is normally polled continuously by one owner
    /// (e.g. a caller's event loop); this handle lets a *different* task push
    /// text into the same live session concurrently, without contending for
    /// `&mut Session` — it just clones the outbound command sender, which
    /// `send_client_text` already only needed `&self` for.
    pub fn text_sender(&self) -> ClientTextSender {
        ClientTextSender {
            cmd_tx: self.cmd_tx.clone(),
        }
    }
}

/// A cloneable handle for sending client-text turns into a live [`Session`],
/// obtained via [`Session::text_sender`]. See that method's docs for why this
/// exists (letting a `send()`-style caller reach the session without owning
/// the `&mut self` used for `recv_event`).
#[derive(Clone)]
pub struct ClientTextSender {
    cmd_tx: mpsc::Sender<Command>,
}

impl ClientTextSender {
    /// Send a client text turn. Identical wire effect to
    /// [`Session::send_client_text`], including its delivery receipt.
    pub async fn send_client_text(&self, text: &str) -> Result<ControlReceipt, SessionError> {
        let (ack, receipt) = ControlReceipt::pair();
        self.cmd_tx
            .send(Command::ClientText(text.to_string(), ack))
            .await
            .map_err(|_| SessionError::Closed)?;
        Ok(receipt)
    }
}

/// The reconnect/resumption driver, run inside a spawned task. Owns the
/// transport and the whole lifecycle; communicates with the caller only over
/// `cmd_rx` (in) and `events` (out).
#[allow(clippy::too_many_arguments)] // internal driver: params are the lifecycle wiring
async fn driver_task<T: Transport>(
    mut transport: T,
    cfg: ClientConfig,
    mut reconnect: Reconnector<T>,
    mut handle: Option<String>,
    mut backoff: Backoff,
    mut rstate: ReconnectState,
    mut cmd_rx: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    let mut is_reconnect = false;
    loop {
        let mut opening = Some(Event::SessionOpened {
            is_reconnect,
            resumed: is_reconnect && handle.is_some(),
        });
        let setup = tokio::select! {
            _ = events.closed() => return,
            result = send_setup(&mut transport, &cfg, &handle) => result,
        };
        let setup_timeout = tokio::time::sleep(SETUP_BUDGET);
        tokio::pin!(setup_timeout);
        // Hold at most one parsed frame. While the receiver is full, keep
        // taking commands so a caller enqueuing a tool reply can resume reads.
        let mut pending = VecDeque::new();
        let mut goaway = false;
        let (end, reason) = loop {
            if setup.is_err() {
                break (EndKind::Resumable, synth_reason("setup failed"));
            }
            if goaway && pending.is_empty() {
                break (EndKind::Resumable, synth_reason("goAway"));
            }
            tokio::select! {
                _ = events.closed() => {
                    if opening.is_none() {
                        drain_queued_controls(&mut transport, &mut cmd_rx).await;
                    }
                    return;
                }
                _ = &mut setup_timeout, if opening.is_some() => {
                    break (EndKind::Resumable, synth_reason("setup timed out"));
                }
                Ok(slot) = events.reserve(), if !pending.is_empty() => {
                    if let Some(event) = pending.pop_front() {
                        slot.send(event);
                    }
                }
                cmd = cmd_rx.recv(), if opening.is_none() => match cmd {
                    Some(c) => {
                        if write_cmd(&mut transport, c).await.is_err() {
                            break (EndKind::Resumable, synth_reason("send error"));
                        }
                    }
                    None => return, // all command senders dropped -> caller gone
                },
                msg = transport.recv(), if pending.is_empty() => match msg {
                    Some(Ok(bytes)) => {
                        // DIAG (gated on KUTSU_GEMINI_DIAG=1): compact summary of
                        // every inbound server message, to see what Gemini does
                        // during the silence windows where it stops replying.
                        if std::env::var("KUTSU_GEMINI_DIAG").as_deref() == Ok("1") {
                            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                                let keys: Vec<String> = v.as_object()
                                    .map(|o| o.keys().cloned().collect())
                                    .unwrap_or_default();
                                let sc = &v["serverContent"];
                                tracing::info!(
                                    target: "gemini_diag",
                                    ?keys,
                                    model_turn = !sc["modelTurn"].is_null(),
                                    turn_complete = !sc["turnComplete"].is_null(),
                                    generation_complete = !sc["generationComplete"].is_null(),
                                    interrupted = !sc["interrupted"].is_null(),
                                    input_tx = !sc["inputTranscription"].is_null(),
                                    output_tx = !sc["outputTranscription"].is_null(),
                                    "server msg"
                                );
                            }
                        }
                        // Malformed frames are skipped (never fatal).
                        if let Ok(evs) = wire::parse_server_message(&bytes) {
                            for se in evs {
                                match absorb(se, &mut handle, &mut opening) {
                                    Absorbed::Emit(ev) => pending.push_back(ev),
                                    Absorbed::GoAway => goaway = true,
                                    Absorbed::Ignore => {}
                                }
                            }
                        }
                    }
                    Some(Err(TransportError::Closed(r))) => break (EndKind::RemoteClose, r),
                    Some(Err(_)) => break (EndKind::Resumable, synth_reason("transport error")),
                    None => break (EndKind::RemoteClose, synth_reason("stream ended")),
                },
            }
        };

        drop(transport);
        // A failed write can interrupt delivery halfway through a received
        // frame. Finish it before reporting a reopen or terminal close. The
        // caller may need a command receipt before it can read more events.
        for event in pending {
            if !matches!(
                drain_until(&mut cmd_rx, events.send(event)).await,
                ControlFlow::Continue(Ok(()))
            ) {
                return;
            }
        }

        // A no-progress close whose code says the request itself is invalid
        // (not a transient/server condition) can never succeed on retry: the
        // reconnect would re-send the identical, still-invalid setup. Terminate
        // instead of storming it forever. This is the WS-1007 class (a malformed
        // setup schema). Only fatal before any progress — a permanent-coded drop
        // on a session that already reached setupComplete stays retryable.
        let ready = opening.is_none();
        if ready || !is_permanent_close(reason.code) {
            let next = tokio::select! {
                _ = events.closed() => return,
                result = reconnect_loop(
                    &mut reconnect, &mut backoff, &mut rstate, &cfg,
                    &mut handle, ready, end, &mut cmd_rx,
                ) => result,
            };
            if let Ok(next) = next {
                transport = next;
                is_reconnect |= ready;
                continue;
            }
        }

        // Release any blocked command senders before waiting for the caller
        // to make room for the terminal event.
        discard_queued(&mut cmd_rx);
        let _ = events.send(Event::SessionClosed { reason }).await;
        return;
    }
}

/// What one parsed server event maps to.
enum Absorbed {
    Emit(Event),
    GoAway,
    Ignore,
}

/// Map one parsed server event onto internal state or a surfaced [`Event`].
/// Only the first setup acknowledgement on this transport opens the session.
fn absorb(se: ServerEvent, handle: &mut Option<String>, opening: &mut Option<Event>) -> Absorbed {
    match se {
        ServerEvent::SetupComplete => opening.take().map_or(Absorbed::Ignore, Absorbed::Emit),
        ServerEvent::GoAway => Absorbed::GoAway,
        _ if opening.is_some() => Absorbed::Ignore,
        ServerEvent::OutputAudio(pcm) => Absorbed::Emit(Event::OutputAudio(pcm)),
        ServerEvent::Transcript { role, text, final_ } => {
            Absorbed::Emit(Event::Transcript { role, text, final_ })
        }
        ServerEvent::Affect { role, label } => Absorbed::Emit(Event::Affect { role, label }),
        ServerEvent::Interrupted => Absorbed::Emit(Event::Interrupted),
        ServerEvent::TurnComplete => Absorbed::Emit(Event::TurnComplete),
        ServerEvent::ToolCall { name, id, args } => {
            Absorbed::Emit(Event::ToolCall { name, id, args })
        }
        ServerEvent::ResumptionUpdate {
            new_handle,
            resumable,
        } => {
            // Per Google's session-management guidance, handle retention is
            // conditioned on BOTH fields: `resumable: false` means the stored
            // handle is stale and must be cleared (a reconnect must never
            // replay it), regardless of whether a `newHandle` accompanies it.
            // Only when the session is still resumable does a fresh handle
            // (when present) replace the stored one.
            if !resumable {
                *handle = None;
            } else if let Some(h) = new_handle {
                *handle = Some(h);
            }
            Absorbed::Ignore
        }
    }
}

/// Send `setup` (carrying the latest stored handle) on `transport`.
async fn send_setup<T: Transport>(
    transport: &mut T,
    cfg: &ClientConfig,
    handle: &Option<String>,
) -> Result<(), TransportError> {
    let mut setup = cfg.setup.clone();
    setup.resume_handle = handle.clone();
    write_frame(transport, wire::build_setup(&setup).to_string())
        .await
        .unwrap_or_else(|| Err(write_budget_expired()))
}

/// One frame, under [`WRITE_BUDGET`]. `None` means the budget expired with the
/// write unfinished.
///
/// Every write in this task goes through here, and that is the point: the task
/// is detached and never aborted, so a write that never completes parks it —
/// and the connection — for the life of the process. While it is parked the
/// driver also cannot see that the caller left, which is how a hung-up call
/// used to keep its socket.
async fn write_frame<T: Transport>(
    transport: &mut T,
    msg: String,
) -> Option<Result<(), TransportError>> {
    tokio::time::timeout(WRITE_BUDGET, transport.send_text(msg))
        .await
        .ok()
}

/// What the driver tells the live loop when a write ran out of budget: the same
/// shape as a send error, so the attempt ends and the socket is dropped rather
/// than held. On a live call that reopens transparently; on a hung-up one the
/// task exits.
fn write_budget_expired() -> TransportError {
    TransportError::Send(format!(
        "write did not complete within {}s",
        WRITE_BUDGET.as_secs()
    ))
}

/// Perform the byte-identical transport write for one outbound command.
async fn write_cmd<T: Transport>(transport: &mut T, cmd: Command) -> Result<(), TransportError> {
    match cmd {
        Command::Audio(pcm) => {
            // DIAG (KUTSU_GEMINI_DIAG=1): a per-frame WS write should be near-
            // instant (~50 frames/s). If it takes long the socket is
            // backpressuring — uplink audio isn't leaving fast enough, pointing
            // at a throttled/DPI'd network path rather than Gemini's own VAD.
            let msg = wire::build_realtime_input(&pcm);
            let t0 = std::time::Instant::now();
            let r = write_frame(transport, msg).await;
            let ms = t0.elapsed().as_millis();
            if ms > 40 && std::env::var("KUTSU_GEMINI_DIAG").as_deref() == Ok("1") {
                tracing::warn!(target: "gemini_diag", send_ms = ms as u64, "uplink WS send backpressure (network/DPI?)");
            }
            r.unwrap_or_else(|| Err(write_budget_expired()))
        }
        // A control the caller has expired is skipped, not written: the
        // caller was told it is undelivered and may already have replaced it.
        Command::ClientText(t, ack) => {
            if !ack.begin_write() {
                return Ok(());
            }
            write_control(transport, wire::build_client_content(&t), ack).await
        }
        Command::ToolResponse(id, ack) => {
            if !ack.begin_write() {
                return Ok(());
            }
            write_control(transport, wire::build_tool_response(&id), ack).await
        }
    }
}

/// Write one already-claimed control and report its verdict.
///
/// A budget that expires mid-write is `Unknown`, not `Failed`: the frame was
/// offered to the socket and whether it landed is no longer observable — the
/// same answer [`Expiry::InFlight`] gives, and the opposite of the claimed
/// loss a transport refusal reports.
async fn write_control<T: Transport>(
    transport: &mut T,
    msg: String,
    ack: Ack,
) -> Result<(), TransportError> {
    match write_frame(transport, msg).await {
        Some(r) => {
            report(outcome_of(&r), ack);
            r
        }
        None => {
            report(ControlOutcome::Unknown, ack);
            Err(write_budget_expired())
        }
    }
}

/// The write's verdict, in the shape the enqueuing caller is waiting for.
fn outcome_of(r: &Result<(), TransportError>) -> ControlOutcome {
    match r {
        Ok(()) => ControlOutcome::Written,
        Err(e) => ControlOutcome::Failed(e.to_string()),
    }
}

/// Record one non-progressing reconnect attempt: advance the consecutive-failure
/// count, drop the stale handle at the threshold, and report whether the
/// configured attempt budget is now exhausted (→ terminal).
fn note_failure(
    rstate: &mut ReconnectState,
    cfg: &ClientConfig,
    handle: &mut Option<String>,
) -> bool {
    if rstate.on_failure() {
        *handle = None; // stale handle after N consecutive failures
    }
    matches!(cfg.max_reconnect_attempts, Some(max) if rstate.fails() >= max)
}

async fn connect_attempt<T>(reconnect: &mut Reconnector<T>) -> Result<T, SessionError> {
    tokio::time::timeout(CONNECT_BUDGET, reconnect())
        .await
        .map_err(|_| TransportError::Connect("connection attempt timed out".into()))?
}

/// Reconnect for a just-ended attempt: apply the bookkeeping, then back off and
/// (re)connect — retrying with escalating backoff and stale-handle drop — until
/// a fresh transport is open or the attempt budget is exhausted. The driver
/// performs the same setup handshake on every transport.
///
/// Crucially, throughout the backoff it **drains and discards** inbound commands
/// (`drain_until`): audio queued during the outage is stale, and draining it
/// keeps the caller's bounded command channel from blocking — this is what
/// prevents caller audio traffic from starving the reconnect. The backoff sleep
/// itself runs to completion regardless of how many commands arrive.
///
/// Recovery of any control message (a settled agent reply, a provider ack) that
/// the caller enqueues during the outage is deliberately NOT done here: the
/// crate does not own call semantics. `SessionOpened { is_reconnect: true, .. }`
/// is the caller's signal to react (drain stale uplink, send a resume cue) —
/// mirroring kutsu, which keeps this decision in the caller rather than blindly
/// replaying queued commands (a replay would race the server's own turn-resume
/// on a warm reconnect).
#[allow(clippy::too_many_arguments)] // internal driver: params are the lifecycle wiring
async fn reconnect_loop<T: Transport>(
    reconnect: &mut Reconnector<T>,
    backoff: &mut Backoff,
    rstate: &mut ReconnectState,
    cfg: &ClientConfig,
    handle: &mut Option<String>,
    progressed: bool,
    end: EndKind,
    cmd_rx: &mut mpsc::Receiver<Command>,
) -> Result<T, ()> {
    // Bookkeeping for the attempt that just ended: Resumable is always a
    // failure; RemoteClose is success iff progress was made.
    let success = matches!(end, EndKind::RemoteClose) && progressed;
    if success {
        rstate.on_success();
        backoff.reset();
    } else if note_failure(rstate, cfg, handle) {
        return Err(());
    }

    loop {
        // Back off before (re)connecting, draining stale commands meanwhile.
        if let ControlFlow::Break(()) =
            drain_until(cmd_rx, tokio::time::sleep(backoff.next_delay())).await
        {
            return Err(()); // caller gone
        }

        if let Ok(t) = connect_attempt(reconnect).await {
            return Ok(t);
        }
        if note_failure(rstate, cfg, handle) {
            return Err(());
        }
    }
}

/// Settle stale commands while disconnected, without restarting the
/// in-flight event send or backoff timer. Stop if the caller leaves.
async fn drain_until<T>(
    cmd_rx: &mut mpsc::Receiver<Command>,
    wait: impl Future<Output = T>,
) -> ControlFlow<(), T> {
    tokio::pin!(wait);
    loop {
        tokio::select! {
            result = &mut wait => return ControlFlow::Continue(result),
            cmd = cmd_rx.recv() => {
                match cmd {
                    None => return ControlFlow::Break(()),
                    Some(c) => discard(c),
                }
            }
        }
    }
}

/// Write what the caller already queued, now that it is gone.
///
/// The event receiver closing is how the driver learns the caller left, and a
/// caller normally leaves right after enqueuing its last control: it
/// acknowledges the model's closing tool call and then releases the session.
/// Those controls have receipts waiting on them, so ending the task on the
/// closed receiver alone would strand an acknowledgement the connection was
/// perfectly able to carry, and the model's last turn would go unanswered.
///
/// Closing the command channel first is what makes the backlog finite: a
/// `ClientTextSender` the caller handed to another task outlives the session
/// handle, and a reply enqueued now has to be refused rather than written to a
/// connection that is already going — and then reported as delivered.
async fn drain_queued_controls<T: Transport>(
    transport: &mut T,
    cmd_rx: &mut mpsc::Receiver<Command>,
) {
    cmd_rx.close();
    let backlog = async {
        while let Ok(cmd) = cmd_rx.try_recv() {
            // Queued audio carries no receipt and has no listener left, and on
            // the backpressured link that let the backlog build, writing it
            // first can spend the caller's whole deadline before reaching the
            // acknowledgement this drain exists for. Settling it by `discard`
            // rather than skipping the variant keeps the decision exhaustive:
            // a later command that does carry a receipt cannot slip through
            // into the write unexamined.
            if matches!(cmd, Command::Audio(_)) {
                discard(cmd);
                continue;
            }
            if write_cmd(transport, cmd).await.is_err() {
                break;
            }
        }
    };
    // The budget cuts off a write that never completes. The control it was
    // writing keeps its claim and its `Ack` goes down with the cancelled
    // future, which reports `Unknown` — the honest answer for a frame that may
    // or may not have been taken by the socket.
    let _ = tokio::time::timeout(CALLER_GONE_DRAIN, backlog).await;
    // A refused write, or one that outran the budget, leaves the rest of the
    // queue unreached: settle it here, at the exit that knows none of it was
    // written, rather than leave it to the `Ack` drops at task teardown.
    discard_queued(cmd_rx);
}

/// Settle the caller's queue without writing any of it.
///
/// `Ack`'s own `Drop` would answer `Discarded` for every buffered command once
/// the channel goes, so this is not what keeps a verdict from being lost. It
/// settles them at the exit that knows they were never written, while that is
/// still obvious, instead of leaving the answer to be inferred from a claim
/// flag at teardown.
fn discard_queued(cmd_rx: &mut mpsc::Receiver<Command>) {
    cmd_rx.close();
    while let Ok(cmd) = cmd_rx.try_recv() {
        discard(cmd);
    }
}

/// A synthetic close reason for ends that carry no server close frame.
/// WS close codes that mean the request we sent is itself invalid, so
/// reconnecting and re-sending the identical setup can never succeed: 1002
/// (protocol error), 1003 (unsupported data), 1007 (invalid payload — Gemini
/// Live uses it for setup/schema validation failures). Transient/server codes
/// (1006 abnormal, 1011 server error, 1012/1013 restart/overloaded) stay
/// retryable.
fn is_permanent_close(code: u16) -> bool {
    matches!(code, 1002 | 1003 | 1007)
}

fn synth_reason(reason: &str) -> CloseReason {
    CloseReason {
        code: 0,
        reason: reason.to_string(),
    }
}

// --- Pure reconnect policy (ported from kutsu's `src/reconnect.rs`). ---------

/// Exponential backoff: `base` → ×2 → capped at `max`.
struct Backoff {
    current_ms: u64,
    base_ms: u64,
    max_ms: u64,
}

impl Backoff {
    fn new(base_ms: u64, max_ms: u64) -> Self {
        Backoff {
            current_ms: base_ms,
            base_ms,
            max_ms,
        }
    }

    fn next_delay(&mut self) -> std::time::Duration {
        let d = std::time::Duration::from_millis(self.current_ms);
        self.current_ms = (self.current_ms * 2).min(self.max_ms);
        d
    }

    fn reset(&mut self) {
        self.current_ms = self.base_ms;
    }
}

/// Consecutive-failure counter that signals when the (likely stale) resumption
/// handle should be dropped.
struct ReconnectState {
    fails: u32,
    reset_handle_after: u32,
}

impl ReconnectState {
    fn new(reset_handle_after: u32) -> Self {
        ReconnectState {
            fails: 0,
            reset_handle_after,
        }
    }

    fn on_success(&mut self) {
        self.fails = 0;
    }

    /// Record a failure; returns true when the caller should drop the handle.
    fn on_failure(&mut self) -> bool {
        self.fails += 1;
        self.reset_handle_after != 0 && self.fails >= self.reset_handle_after
    }

    /// The current consecutive-failure count (drives the terminal attempt bound).
    fn fails(&self) -> u32 {
        self.fails
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::FakeTransport;

    fn cfg() -> ClientConfig {
        ClientConfig {
            model: Model::HalfCascade,
            api_key: "K".into(),
            proxy: None,
            setup: SetupConfig {
                model: Model::HalfCascade,
                model_id_override: None,
                voice: "Autonoe".into(),
                language: Some("en-US".into()),
                system_instruction: "Be nice.".into(),
                temperature: 0.8,
                functions: Vec::new(),
                resume_handle: None,
            },
            // Matches kutsu: unbounded reconnect (backoff caps at 5s). Tests
            // that need deterministic termination override with `Some(n)`.
            max_reconnect_attempts: None,
        }
    }

    /// A reconnector that always fails.
    fn no_reconnect() -> Reconnector<FakeTransport> {
        Box::new(|| {
            Box::pin(async {
                Err(SessionError::Transport(TransportError::Connect(
                    "no reconnect".into(),
                )))
            })
        })
    }

    /// A reconnector that hands back `next` exactly once, then fails.
    fn once(next: FakeTransport) -> Reconnector<FakeTransport> {
        let mut slot = Some(next);
        Box::new(move || {
            let t = slot.take();
            Box::pin(async move {
                t.ok_or(SessionError::Transport(TransportError::Connect(
                    "drained".into(),
                )))
            })
        })
    }

    /// A reconnector that yields `n` accept-then-close transports (each accepts
    /// `setup`, then closes before any `setupComplete` — i.e. no progress),
    /// then fails.
    fn accept_then_close(n: usize) -> Reconnector<FakeTransport> {
        let mut queue: std::collections::VecDeque<FakeTransport> = (0..n)
            .map(|_| {
                let mut t = FakeTransport::new(false);
                t.push_close(1013, "overloaded");
                t
            })
            .collect();
        Box::new(move || {
            let t = queue.pop_front();
            Box::pin(async move {
                t.ok_or(SessionError::Transport(TransportError::Connect(
                    "drained".into(),
                )))
            })
        })
    }

    /// Poll `sent` until it has at least `n` frames (the driver task writes
    /// asynchronously), or panic after a bounded number of yields.
    async fn wait_for_sent(sent: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, n: usize) {
        for _ in 0..1000 {
            if sent.lock().unwrap().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!(
            "timed out waiting for {n} sent frames (have {})",
            sent.lock().unwrap().len()
        );
    }

    #[tokio::test]
    async fn first_open_emits_session_opened_and_sends_setup() {
        let mut fake = FakeTransport::new(true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let sent = fake.sent.clone();
        let mut s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();

        let ev = s.recv_event().await;
        assert!(matches!(
            ev,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));
        // setup was captured on the fake as the first outgoing frame.
        assert!(sent.lock().unwrap()[0].contains("\"setup\""));
    }

    #[tokio::test(start_paused = true)]
    async fn silent_setup_never_opens_or_writes_queued_commands() {
        let mut fake = FakeTransport::new(true);
        fake.push_data(br#"{"sessionResumptionUpdate":{"newHandle":"H1"}}"#.to_vec());
        let sent = fake.sent.clone();
        let mut c = cfg();
        c.max_reconnect_attempts = Some(1);
        let mut session = Session::connect_with_transport(c, fake, no_reconnect())
            .await
            .unwrap();
        let receipt = session.send_client_text("greeting").await.unwrap();
        session.send_audio(&[1, 2]).await.unwrap();
        assert!(matches!(
            tokio::time::timeout(SETUP_BUDGET * 2, session.recv_event()).await,
            Ok(Some(Event::SessionClosed { .. }))
        ));
        assert_eq!(receipt.outcome().await.unwrap(), ControlOutcome::Discarded);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_reconnect_ends_on_hangup_even_with_a_text_sender() {
        let mut first = FakeTransport::new(false);
        first.push_data(br#"{"setupComplete":{}}"#.to_vec());
        first.push_close(1011, "restart");
        let (entered, mut attempts) = mpsc::channel(1);
        let reconnect: Reconnector<FakeTransport> = Box::new(move || {
            let entered = entered.clone();
            Box::pin(async move {
                entered.send(()).await.unwrap();
                std::future::pending().await
            })
        });
        let session = Session::connect_with_transport(cfg(), first, reconnect)
            .await
            .unwrap();
        let sender = session.text_sender();
        assert_eq!(attempts.recv().await, Some(()));
        // The first attempt times out on its own. The next must be cancelled
        // by hangup even though the command channel still has a sender.
        assert_eq!(
            tokio::time::timeout(CONNECT_BUDGET * 2, attempts.recv()).await,
            Ok(Some(()))
        );
        drop(session);
        tokio::time::timeout(Duration::from_secs(1), sender.cmd_tx.closed())
            .await
            .expect("hung reconnect kept the driver alive");
        assert_eq!(attempts.recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn full_event_queue_keeps_draining_tool_replies() {
        let mut fake = FakeTransport::new(true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        for _ in 0..EVENT_CAPACITY {
            fake.push_data(br#"{"serverContent":{"turnComplete":true}}"#.to_vec());
        }
        let mut session = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while session.events.len() < EVENT_CAPACITY {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let mut receipts = Vec::new();
            for _ in 0..=CMD_CAPACITY {
                receipts.push(session.send_tool_response("ack").await.unwrap());
            }
            for receipt in receipts {
                assert_eq!(receipt.outcome().await.unwrap(), ControlOutcome::Written);
            }
            assert!(matches!(
                session.recv_event().await,
                Some(Event::SessionOpened { .. })
            ));
            for _ in 0..EVENT_CAPACITY {
                assert!(matches!(
                    session.recv_event().await,
                    Some(Event::TurnComplete)
                ));
            }
        })
        .await
        .expect("the two bounded queues deadlocked or lost an event");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_write_preserves_received_calls_before_reopening() {
        let mut first = FakeTransport::failing_writes_after(1, true);
        first.push_data(br#"{"setupComplete":{}}"#.to_vec());
        for _ in 0..EVENT_CAPACITY - 2 {
            first.push_data(br#"{"serverContent":{"turnComplete":true}}"#.to_vec());
        }
        // The first call fills the queue, proving the driver has received
        // both remaining calls in the same frame before the write fails.
        first.push_data(
            br#"{"toolCall":{"functionCalls":[
                {"name":"consult_agent","id":"1"},
                {"name":"consult_agent","id":"2"},
                {"name":"end_session","id":"3"}
            ]}}"#
                .to_vec(),
        );
        let mut next = FakeTransport::new(true);
        next.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let mut session = Session::connect_with_transport(cfg(), first, once(next))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while session.events.len() < EVENT_CAPACITY {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let failed = session.send_tool_response("previous").await.unwrap();
            assert!(matches!(
                failed.outcome().await,
                Ok(ControlOutcome::Failed(_))
            ));
            let stale = session.send_tool_response("stale").await.unwrap();
            assert_eq!(stale.outcome().await.unwrap(), ControlOutcome::Discarded);

            assert!(matches!(
                session.recv_event().await,
                Some(Event::SessionOpened { .. })
            ));
            for _ in 0..EVENT_CAPACITY - 2 {
                assert!(matches!(
                    session.recv_event().await,
                    Some(Event::TurnComplete)
                ));
            }
            for expected in ["1", "2", "3"] {
                assert!(
                    matches!(
                        session.recv_event().await,
                        Some(Event::ToolCall { id, .. }) if id == expected
                    ),
                    "missing or reordered tool call {expected}"
                );
            }
            assert!(matches!(
                session.recv_event().await,
                Some(Event::SessionOpened {
                    is_reconnect: true,
                    ..
                })
            ));
        })
        .await
        .expect("failed write stalled event delivery or command receipts");
    }

    #[tokio::test]
    async fn events_surface_in_order_from_scripted_frames() {
        // base64 "AAABAAIAAwA=" -> i16 LE [0,1,2,3].
        let mut fake = FakeTransport::new(true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        fake.push_data(
            br#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"data":"AAABAAIAAwA="}}]}}}"#
                .to_vec(),
        );
        fake.push_data(
            br#"{"serverContent":{"outputTranscription":{"text":"Hi","finished":true}}}"#.to_vec(),
        );
        fake.push_data(
            br#"{"toolCall":{"functionCalls":[{"name":"end_call","id":"c1","args":{"d":"x"}}]}}"#
                .to_vec(),
        );
        fake.push_data(br#"{"serverContent":{"turnComplete":true}}"#.to_vec());
        fake.push_data(br#"{"serverContent":{"interrupted":true}}"#.to_vec());

        let mut s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));
        assert!(
            matches!(s.recv_event().await, Some(Event::OutputAudio(a)) if a == vec![0, 1, 2, 3])
        );
        assert!(matches!(
            s.recv_event().await,
            Some(Event::Transcript { role: Role::Model, text, final_: true }) if text == "Hi"
        ));
        assert!(matches!(
            s.recv_event().await,
            Some(Event::ToolCall { name, id, .. }) if name == "end_call" && id == "c1"
        ));
        assert!(matches!(s.recv_event().await, Some(Event::TurnComplete)));
        assert!(matches!(s.recv_event().await, Some(Event::Interrupted)));
    }

    #[tokio::test(start_paused = true)]
    async fn resumption_handle_stored_not_surfaced_then_replayed_on_reconnect() {
        let mut first = FakeTransport::new(false);
        first.push_data(br#"{"setupComplete":{}}"#.to_vec());
        first.push_data(br#"{"sessionResumptionUpdate":{"newHandle":"H1"}}"#.to_vec());
        first.push_close(1011, "server restart");

        let mut second = FakeTransport::new(true);
        second.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let second_sent = second.sent.clone();

        let mut s = Session::connect_with_transport(cfg(), first, once(second))
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));
        // The handle update surfaces nothing; the next event is the transparent
        // reopen. It re-sent setup carrying "H1", so `resumed` is true.
        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: true,
                resumed: true
            })
        ));

        let setup = &second_sent.lock().unwrap()[0];
        assert!(setup.contains("\"setup\""));
        assert!(
            setup.contains("H1"),
            "reopened setup must carry the stored handle: {setup}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resumable_false_clears_stored_handle_before_reconnect() {
        // Defect A regression: a `sessionResumptionUpdate` with
        // `resumable:false` (no `newHandle`) must clear a previously-stored
        // handle, so the next reconnect does NOT replay a stale handle.
        let mut first = FakeTransport::new(false);
        first.push_data(br#"{"setupComplete":{}}"#.to_vec());
        first.push_data(
            br#"{"sessionResumptionUpdate":{"newHandle":"H1","resumable":true}}"#.to_vec(),
        );
        first.push_data(br#"{"sessionResumptionUpdate":{"resumable":false}}"#.to_vec());
        first.push_close(1011, "server restart");

        let mut second = FakeTransport::new(true);
        second.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let second_sent = second.sent.clone();

        let mut s = Session::connect_with_transport(cfg(), first, once(second))
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));
        // The handle was stored then cleared before the close, so the reopen
        // is fresh (no stored handle to resume with).
        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: true,
                resumed: false
            })
        ));

        let setup = &second_sent.lock().unwrap()[0];
        assert!(setup.contains("\"setup\""));
        assert!(
            !setup.contains("H1"),
            "stale handle must be dropped after resumable:false, got: {setup}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn control_commands_queued_during_backoff_are_dropped_signal_is_observable() {
        // Deliberate design (mirrors kutsu): the crate does NOT replay commands
        // queued during an outage. Control messages (ClientText/ToolResponse)
        // are dropped along with stale audio; recovery is the caller's job,
        // driven by the observable `SessionOpened { is_reconnect: true }`
        // signal. This guards against a regression back to in-crate replay,
        // which would race the server's own turn-resume on a warm reconnect and
        // duplicate a reply the caller already heard.
        let mut first = FakeTransport::new(false);
        first.push_data(br#"{"setupComplete":{}}"#.to_vec());
        first.push_close(1011, "server restart");

        let mut second = FakeTransport::new(true);
        second.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let second_sent = second.sent.clone();

        let mut s = Session::connect_with_transport(cfg(), first, once(second))
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));

        // Enqueued while the transport is down (backoff).
        let text = s.send_client_text("settled reply").await.unwrap();
        let ack = s.send_tool_response("call-1").await.unwrap();

        // The reconnect is observable — this is the caller's recovery hook.
        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: true,
                ..
            })
        ));

        // Dropping them is only half the contract: each sender must be told,
        // so a caller can tell a reply that reached the model from one that
        // died with the connection instead of assuming the queue spoke for
        // the wire.
        assert_eq!(
            text.outcome().await.unwrap(),
            ControlOutcome::Discarded,
            "a reply dropped during backoff must report Discarded"
        );
        assert_eq!(
            ack.outcome().await.unwrap(),
            ControlOutcome::Discarded,
            "a tool acknowledgement dropped during backoff must report Discarded"
        );

        // Only the re-sent setup reached the reopened transport; the queued
        // control commands were dropped, NOT replayed.
        let sent = second_sent.lock().unwrap();
        assert_eq!(
            sent.len(),
            1,
            "only setup replayed on reopen; control commands dropped: {sent:?}"
        );
        assert!(sent[0].contains("\"setup\""));
    }

    #[tokio::test]
    async fn a_written_control_reports_written_and_a_refused_one_reports_failed() {
        // The other two thirds of the outcome contract. A transport that
        // always accepts the frame cannot establish the failure half, which is
        // why `FakeTransport::failing_writes` exists.
        let mut ok = FakeTransport::new(true);
        ok.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let s = Session::connect_with_transport(cfg(), ok, no_reconnect())
            .await
            .unwrap();
        assert_eq!(
            s.send_client_text("delivered")
                .await
                .unwrap()
                .outcome()
                .await
                .unwrap(),
            ControlOutcome::Written
        );

        let bad = FakeTransport::failing_writes_after(0, true);
        let bad_sent = bad.sent.clone();
        // Setup itself fails on this transport, and with no reconnector the
        // driver ends; a control enqueued before that either reports the
        // refused write or finds the driver already gone. Both are explicit
        // failures — what must never happen is a silent success.
        let s = Session::connect_with_transport(cfg(), bad, no_reconnect()).await;
        if let Ok(s) = s {
            match s.send_client_text("refused").await {
                Ok(receipt) => match receipt.outcome().await {
                    Ok(ControlOutcome::Failed(reason)) => {
                        assert!(reason.contains("refused"), "carries the cause: {reason}")
                    }
                    Ok(ControlOutcome::Discarded) | Err(SessionError::Closed) => {}
                    other => panic!("a refused write must not report success: {other:?}"),
                },
                Err(SessionError::Closed) => {}
                Err(e) => panic!("unexpected enqueue error: {e}"),
            }
        }
        // The attempt is recorded either way: "tried and failed" is not the
        // same as "never tried".
        assert!(
            !bad_sent.lock().unwrap().is_empty(),
            "the failing transport must still record the attempted write"
        );
    }

    #[tokio::test]
    async fn an_expired_control_is_never_written_and_an_in_flight_one_says_so() {
        // Setup is accepted; the next write parks on the stall, so the first
        // text is in flight on the transport and the second is queued behind
        // it. Expiring them must tell the two apart, and the expired queued
        // one must be skipped when the driver gets to it.
        let mut fake = FakeTransport::stalling_writes_after(1, true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let sent = fake.sent.clone();
        let stall = Arc::clone(&fake.stall);
        let s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();

        let first = s.send_client_text("first").await.unwrap();
        let second = s.send_client_text("second").await.unwrap();
        // The stalled write has been handed to the transport (setup + first).
        wait_for_sent(&sent, 2).await;

        assert_eq!(
            second.expire(),
            Expiry::Unwritten,
            "a control the driver has not reached is withdrawn outright"
        );
        assert_eq!(
            first.expire(),
            Expiry::InFlight,
            "a control already on the transport cannot be withdrawn"
        );

        // Release the stalled write; the driver then reaches the expired
        // control and must skip it, so the next live one lands right after.
        // Every write past setup parks, so the next one needs its permit too.
        stall.add_permits(2);
        s.send_client_text("third")
            .await
            .unwrap()
            .outcome()
            .await
            .unwrap();
        let sent = sent.lock().unwrap();
        assert!(
            !sent.iter().any(|f| f.contains("second")),
            "an expired control must never be written, got {sent:?}"
        );
        assert!(sent.last().unwrap().contains("third"));
    }

    #[tokio::test]
    async fn dropping_a_receipt_withdraws_a_queued_control_but_not_a_started_write() {
        // Dropping a receipt is how a cancelled caller gives up: the future
        // holding it is destroyed without reaching `expire`. A control the
        // driver has not started must be withdrawn all the same, or the reply
        // nobody is waiting for any more gets spoken once the driver catches
        // up. A write already handed to the transport is past withdrawing and
        // must still go out.
        let mut fake = FakeTransport::stalling_writes_after(1, true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let sent = fake.sent.clone();
        let stall = Arc::clone(&fake.stall);
        let s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();

        let in_flight = s.send_client_text("already writing").await.unwrap();
        let queued = s.send_client_text("abandoned").await.unwrap();
        // Setup plus the first text are on the transport; the second is
        // queued behind the stalled write.
        wait_for_sent(&sent, 2).await;

        drop(queued);
        drop(in_flight);

        // Three permits, not two: without the withdrawal the abandoned write
        // takes one of them, and a budget of two would leave this test hanging
        // on `live` instead of failing on the assertion below.
        stall.add_permits(3);
        s.send_client_text("live")
            .await
            .unwrap()
            .outcome()
            .await
            .unwrap();
        let sent = sent.lock().unwrap();
        assert!(
            !sent.iter().any(|f| f.contains("abandoned")),
            "a dropped receipt withdraws its queued control, got {sent:?}"
        );
        assert!(
            sent.iter().any(|f| f.contains("already writing")),
            "dropping a receipt cannot unsend a write already in progress, got {sent:?}"
        );
        assert!(sent.last().unwrap().contains("live"));
    }

    #[tokio::test]
    async fn a_queued_acknowledgement_outlives_the_caller_releasing_the_session() {
        // How a call normally ends: the caller acknowledges the model's closing
        // tool call, then releases the session — which closes the event
        // receiver while the driver is mid-delivery on an event nobody will
        // read now. That failed delivery must not end the task before the
        // queued acknowledgement reaches the wire, or the model's last turn is
        // logged as unanswered on a perfectly healthy connection.
        let mut fake = FakeTransport::new(true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        for _ in 0..EVENT_CAPACITY + 8 {
            fake.push_data(br#"{"serverContent":{"turnComplete":true}}"#.to_vec());
        }
        let scripted = fake.incoming.len();
        let sent = fake.sent.clone();
        let taken = Arc::clone(&fake.taken);
        let s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();

        // Nothing reads events here, so the driver fills the event channel and
        // then parks inside the delivery. Frames are left over in the script,
        // so the count going still with the channel full means the driver is
        // pinned in that delivery rather than racing the acknowledgement below.
        let frames = || taken.load(std::sync::atomic::Ordering::Relaxed);
        let mut parked = 0;
        for _ in 0..200 {
            let before = frames();
            tokio::time::sleep(Duration::from_millis(10)).await;
            if before == frames() && before >= EVENT_CAPACITY {
                parked = before;
                break;
            }
        }
        assert!(
            parked >= EVENT_CAPACITY,
            "the driver never parked delivering events, it took {} frames",
            frames()
        );
        // The other way the count can go still is a driver that read the whole
        // script and parked in `recv` instead — free to take the command below
        // and write it with or without the drain, which would pass this test
        // without testing anything.
        assert!(
            parked < scripted,
            "the script ran out ({parked} of {scripted} frames), so the driver \
             parked waiting for a frame rather than delivering one"
        );

        let ack = s.send_tool_response("last-turn").await.unwrap();
        drop(s);

        assert_eq!(
            ack.outcome().await.unwrap(),
            ControlOutcome::Written,
            "the acknowledgement queued before the caller left must still be written"
        );
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter().any(|f| f.contains("last-turn")),
            "the queued acknowledgement never reached the transport, got {} frames",
            sent.len()
        );
    }

    #[tokio::test]
    async fn a_live_write_that_never_completes_ends_the_attempt_and_reports_unknown() {
        // Mid-call, on a socket that stops draining. The live loop writes from
        // inside its `select!` handler, so a parked write polls nothing else —
        // not the caller's departure, not the drain's budget. Only the write
        // budget releases it, and the control it was writing is unknown rather
        // than lost: the frame was offered to the socket.
        tokio::time::pause();
        let mut fake = FakeTransport::stalling_writes_after(1, true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let sent = fake.sent.clone();
        // Budget the reconnection out, so "the attempt ended" is observable as
        // a closed stream instead of a transparent reopen.
        let mut client = cfg();
        client.max_reconnect_attempts = Some(1);
        let mut s = Session::connect_with_transport(client, fake, no_reconnect())
            .await
            .unwrap();

        let receipt = s
            .send_client_text("into a socket that stopped")
            .await
            .unwrap();
        assert_eq!(
            receipt.outcome().await.unwrap(),
            ControlOutcome::Unknown,
            "a write the budget cut off is unknown, not a confirmed loss"
        );
        assert!(
            sent.lock()
                .unwrap()
                .iter()
                .any(|f| f.contains("into a socket that stopped")),
            "the write was attempted before the budget expired"
        );

        // And the task let go of the connection rather than sitting on the
        // parked write for the life of the process.
        let mut closed = false;
        while let Some(event) = s.recv_event().await {
            if matches!(event, Event::SessionClosed { .. }) {
                closed = true;
                break;
            }
        }
        assert!(
            closed,
            "a write past its budget must end the attempt, not park the driver"
        );
    }

    #[tokio::test]
    async fn a_drain_write_cut_off_by_its_budget_reports_unknown_not_lost() {
        // Same hangup, on a socket that has stopped taking frames: the drain's
        // budget cuts the write off so the task cannot be leaked on it. The
        // acknowledgement was already handed to the transport by then, so the
        // only honest verdict is that nobody knows — reporting it lost would
        // name a model turn unanswered that may well have been answered, and
        // reporting it written would claim a delivery that may not exist.
        tokio::time::pause();
        let mut fake = FakeTransport::stalling_writes_after(1, true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        for _ in 0..EVENT_CAPACITY + 8 {
            fake.push_data(br#"{"serverContent":{"turnComplete":true}}"#.to_vec());
        }
        let scripted = fake.incoming.len();
        let sent = fake.sent.clone();
        let taken = Arc::clone(&fake.taken);
        let s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();

        let frames = || taken.load(std::sync::atomic::Ordering::Relaxed);
        let mut parked = 0;
        for _ in 0..200 {
            let before = frames();
            tokio::time::sleep(Duration::from_millis(10)).await;
            if before == frames() && before >= EVENT_CAPACITY {
                parked = before;
                break;
            }
        }
        assert!(
            (EVENT_CAPACITY..scripted).contains(&parked),
            "the driver never parked delivering events, it took {} of {scripted} frames",
            frames()
        );

        let ack = s.send_tool_response("last-turn").await.unwrap();
        drop(s);

        // No permit is ever granted, so the write parks and the budget expires.
        // Time is paused: it expires as soon as nothing else can run.
        assert_eq!(
            ack.outcome().await.unwrap(),
            ControlOutcome::Unknown,
            "a write the drain could not finish is unknown, not lost"
        );
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter().any(|f| f.contains("last-turn")),
            "the acknowledgement's write should have been attempted before the cut-off"
        );
    }

    #[tokio::test]
    async fn send_audio_is_byte_identical_to_kutsu() {
        let mut fake = FakeTransport::new(true);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let sent = fake.sent.clone();
        let mut s = Session::connect_with_transport(cfg(), fake, no_reconnect())
            .await
            .unwrap();
        let _ = s.recv_event().await; // SessionOpened (setup already sent)

        s.send_audio(&[0i16, 1i16]).await.unwrap();
        // The driver task writes the enqueued command asynchronously.
        wait_for_sent(&sent, 2).await;

        assert_eq!(
            sent.lock().unwrap().last().unwrap(),
            r#"{"realtime_input":{"audio":{"data":"AAABAA==","mimeType":"audio/pcm;rate=16000"}}}"#
        );
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_close_emits_session_closed_then_none() {
        let mut fake = FakeTransport::new(false);
        fake.push_data(br#"{"setupComplete":{}}"#.to_vec());
        fake.push_close(1011, "boom");

        let mut c = cfg();
        c.max_reconnect_attempts = Some(1);
        let mut s = Session::connect_with_transport(c, fake, no_reconnect())
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));
        match s.recv_event().await {
            Some(Event::SessionClosed { reason }) => assert_eq!(reason.code, 1011),
            other => panic!("expected SessionClosed, got {other:?}"),
        }
        assert!(s.recv_event().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_setup_rejection_terminates_without_reconnect() {
        // A no-progress close with a permanent code (1007 = invalid argument,
        // e.g. a malformed setup schema) must terminate immediately — even with
        // unbounded reconnect attempts (the production setting) and a reconnector
        // that would happily keep accepting. Re-sending an identical invalid
        // setup can never succeed; this is the WS-1007 reconnect-storm class.
        let mut initial = FakeTransport::new(false);
        initial.push_close(1007, "parameters.properties: only allowed for OBJECT type");

        // cfg() has max_reconnect_attempts: None (unbounded). accept_then_close
        // would let the driver reconnect forever if permanence were ignored.
        let mut s = Session::connect_with_transport(cfg(), initial, accept_then_close(100))
            .await
            .unwrap();

        match s.recv_event().await {
            Some(Event::SessionClosed { reason }) => assert_eq!(reason.code, 1007),
            other => panic!("expected terminal SessionClosed(1007), got {other:?}"),
        }
        assert!(s.recv_event().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_close_after_progress_still_reconnects() {
        // Guard against over-classification: a permanent-coded close on an
        // attempt that DID progress (reached setupComplete) is treated as a
        // normal drop and still reconnects — only no-progress setup rejections
        // are fatal.
        let mut initial = FakeTransport::new(false);
        initial.push_data(br#"{"setupComplete":{}}"#.to_vec());
        initial.push_close(1007, "mid-session");

        let mut c = cfg();
        c.max_reconnect_attempts = Some(1);
        let mut second = FakeTransport::new(true);
        second.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let mut s = Session::connect_with_transport(c, initial, once(second))
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));
        // Progressed → the 1007 drop is retried, not fatal.
        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: true,
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn accept_then_close_storm_backs_off_and_terminates_at_the_bound() {
        let mut initial = FakeTransport::new(false);
        initial.push_close(1013, "overloaded");

        let mut c = cfg();
        c.max_reconnect_attempts = Some(3);
        let mut s = Session::connect_with_transport(c, initial, accept_then_close(2))
            .await
            .unwrap();

        let start = tokio::time::Instant::now();

        // None of the three transports acknowledged setup.
        match s.recv_event().await {
            Some(Event::SessionClosed { reason }) => assert_eq!(reason.code, 1013),
            other => panic!("expected SessionClosed after the bound, got {other:?}"),
        }
        assert!(s.recv_event().await.is_none());

        assert!(
            start.elapsed() >= std::time::Duration::from_millis(800),
            "reconnects must back off with an advancing delay, elapsed = {:?}",
            start.elapsed()
        );
    }

    /// The regression the redesign fixes: while the session is reconnecting
    /// (transport closed, backoff pending), the caller keeps sending audio AND
    /// polling events. With the reconnect owned by the driver task, caller
    /// traffic can no longer cancel/starve the backoff — the reopen completes
    /// and `SessionOpened { is_reconnect: true }` is delivered. (Under the old
    /// caller-driven `next_event`, the ~20 ms audio arm cancelled the backoff on
    /// every frame and the reconnect never completed.)
    #[tokio::test(start_paused = true)]
    async fn continuous_audio_does_not_starve_reconnect() {
        let mut first = FakeTransport::new(false);
        first.push_data(br#"{"setupComplete":{}}"#.to_vec());
        first.push_close(1011, "server restart");
        let mut second = FakeTransport::new(true); // stays open after reopen
        second.push_data(br#"{"setupComplete":{}}"#.to_vec());
        let mut s = Session::connect_with_transport(cfg(), first, once(second))
            .await
            .unwrap();

        assert!(matches!(
            s.recv_event().await,
            Some(Event::SessionOpened {
                is_reconnect: false,
                resumed: false
            })
        ));

        // Simulate continuous ~20 ms uplink while awaiting the reopen: enqueue a
        // frame, then poll for an event with a short timeout, repeatedly. The
        // send + recv are sequential (mirrors kutsu's select! where the send runs
        // in the audio-arm body after recv_event resolves), so no borrow clash.
        let mut got_reopen = false;
        for _ in 0..2000 {
            let _ = s.send_audio(&[0i16; 160]).await;
            match tokio::time::timeout(Duration::from_millis(20), s.recv_event()).await {
                Ok(Some(Event::SessionOpened {
                    is_reconnect: true, ..
                })) => {
                    got_reopen = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {} // timeout: keep sending audio, keep waiting
            }
        }
        assert!(
            got_reopen,
            "reconnect must complete despite continuous audio traffic"
        );
    }

    #[test]
    fn backoff_doubles_and_caps_then_resets() {
        let mut b = Backoff::new(300, 5000);
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(300));
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(600));
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(1200));
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(2400));
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(4800));
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(5000)); // capped
        b.reset();
        assert_eq!(b.next_delay(), std::time::Duration::from_millis(300));
    }

    #[test]
    fn reconnect_state_drops_handle_after_n_failures() {
        let mut s = ReconnectState::new(HANDLE_DROP_AFTER);
        assert!(!s.on_failure());
        assert!(!s.on_failure());
        assert!(!s.on_failure());
        assert!(s.on_failure()); // 4th -> drop
        s.on_success();
        assert!(!s.on_failure()); // reset by success
    }
}

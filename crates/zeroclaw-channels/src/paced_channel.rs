//! Per-(channel, peer) outbound pacing wrapper.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::{Mutex, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::attribution::{Attributable, Role};
use zeroclaw_api::channel::{
    Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage,
    ChannelModelPickerRequest, DraftProgress, PollRequest, ProgressEvent, RoomCreationOptions,
    SendMessage,
};
use zeroclaw_config::schema::{DEFAULT_REPLY_QUEUE_DEPTH, HasReplyPacing, PACING_RECIPIENT_CAP};

enum PacedOp {
    /// An ordinary outbound message. Dispatches to `inner.send`.
    Send(SendMessage),
    /// A completed assistant response. Dispatches to `inner.send_final`.
    SendFinal(SendMessage),
    SendPoll(PollRequest),
    /// A terminal draft write. Dispatches to `inner.finalize_draft` so the
    /// channel edits the existing draft rather than posting a new message.
    FinalizeDraft {
        recipient: String,
        message_id: String,
        text: String,
        suppress_voice: bool,
    },
}

impl PacedOp {
    /// The recipient key this op paces against.
    fn recipient(&self) -> &str {
        match self {
            Self::Send(message) | Self::SendFinal(message) => &message.recipient,
            Self::SendPoll(poll) => &poll.recipient,
            Self::FinalizeDraft { recipient, .. } => recipient,
        }
    }

    /// Character count of the payload, for the overflow-drop log.
    fn payload_chars(&self) -> usize {
        match self {
            Self::Send(message) | Self::SendFinal(message) => message.content.chars().count(),
            Self::SendPoll(poll) => {
                poll.question.chars().count()
                    + poll
                        .options
                        .iter()
                        .map(|option| option.chars().count())
                        .sum::<usize>()
            }
            Self::FinalizeDraft { text, .. } => text.chars().count(),
        }
    }

    /// Dispatch to the correct inner-channel method for this op.
    async fn dispatch(self, inner: &Arc<dyn Channel>) -> Result<()> {
        match self {
            Self::Send(message) => inner.send(&message).await,
            Self::SendFinal(message) => inner.send_final(&message).await,
            Self::SendPoll(poll) => inner.send_poll(&poll).await,
            Self::FinalizeDraft {
                recipient,
                message_id,
                text,
                suppress_voice,
            } => {
                inner
                    .finalize_draft(&recipient, &message_id, &text, suppress_voice)
                    .await
            }
        }
    }
}

/// Per-recipient queued operation waiting on its turn through the pacing floor.
struct PendingSend {
    op: PacedOp,
    /// One-shot back-channel for delivering the eventual send result to
    /// the caller. The caller awaits this so a paced `send()` still
    /// returns the inner channel's result rather than swallowing it.
    reply: oneshot::Sender<Result<()>>,
}

impl PendingSend {
    fn is_cancelled_poll(&self) -> bool {
        matches!(self.op, PacedOp::SendPoll(_)) && self.reply.is_closed()
    }
}

/// Per-recipient pacing state.
struct RecipientState {
    /// Wall-clock time after which the next send to this recipient may fire.
    next_allowed_at: Instant,
    /// Pending sends queued behind the floor. Drained FIFO by the worker.
    queue: VecDeque<PendingSend>,
    /// `true` while a worker task owns this recipient's queue. Prevents
    /// spawning a second worker for the same recipient.
    worker_running: bool,
    /// Live while an immediate-path send dispatches. The sender holds the
    /// `Arc`, so a caller that drops `send` mid-dispatch (a notice timeout)
    /// cannot leave the row marked in flight.
    in_flight: Weak<()>,
    /// Sequence counter so the LRU eviction picks the least-recently-touched
    /// recipient when the cap is hit.
    last_touched: u64,
}

impl RecipientState {
    fn in_flight(&self) -> bool {
        self.in_flight.strong_count() > 0
    }
}

pub struct PacedChannel {
    inner: Arc<dyn Channel>,
    // The supervisor owns this alias lifetime. Cloned senders and queued
    // workers all observe the same retirement, even after an alias is reused.
    retired: Option<CancellationToken>,
    pacing: Option<Pacing>,
}

struct Pacing {
    min_interval: Duration,
    queue_depth: usize,
    /// Per-recipient state. `tokio::sync::Mutex` so the worker can hold
    /// the lock across `.await` while draining.
    recipients: Arc<Mutex<RecipientMap>>,
}

/// Bounded recipient map with LRU eviction. Wrapped so the eviction logic
/// stays next to the touch counter rather than scattering.
struct RecipientMap {
    inner: HashMap<String, RecipientState>,
    touch_counter: u64,
}

impl RecipientMap {
    fn new() -> Self {
        Self {
            inner: HashMap::new(),
            touch_counter: 0,
        }
    }

    /// Bump the touch counter and return the new value. Used to stamp
    /// `last_touched` on whatever recipient row is being modified.
    fn touch(&mut self) -> u64 {
        self.touch_counter = self.touch_counter.wrapping_add(1);
        self.touch_counter
    }

    fn evict_if_over_cap(&mut self) {
        if self.inner.len() < PACING_RECIPIENT_CAP {
            return;
        }
        // `iter()` walks the recipients to find the smallest `last_touched`.
        // Idle rows (no queue, no running worker) are preferred; an active
        // row only loses its slot if every other row is even more recent.
        let victim = self
            .inner
            .iter()
            .filter(|(_, s)| s.queue.is_empty() && !s.worker_running && !s.in_flight())
            .min_by_key(|(_, s)| s.last_touched)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim {
            self.inner.remove(&key);
        }
    }
}

impl Attributable for PacedChannel {
    fn role(&self) -> Role {
        self.inner.role()
    }
    fn alias(&self) -> &str {
        self.inner.alias()
    }
}

impl PacedChannel {
    /// Wrap `inner` with a pacing floor sourced from `cfg`. When
    /// `cfg.reply_min_interval_secs() == 0` the inner `Arc` is returned
    /// unchanged so the default config has zero overhead — no wrapper,
    /// no mutex, no allocation.
    pub fn wrap(inner: Arc<dyn Channel>, cfg: &dyn HasReplyPacing) -> Arc<dyn Channel> {
        if cfg.reply_min_interval_secs() == 0 {
            return inner;
        }
        Self::assemble(inner, cfg, None)
    }

    /// Keep a revocation boundary even at zero pacing. The zero-interval
    /// path forwards the borrowed message and allocates no queue or mutex.
    #[cfg(any(test, feature = "channel-telegram", feature = "channel-slack"))]
    pub(crate) fn wrap_supervised(
        inner: Arc<dyn Channel>,
        cfg: &dyn HasReplyPacing,
        retired: CancellationToken,
    ) -> Arc<dyn Channel> {
        Self::assemble(inner, cfg, Some(retired))
    }

    fn assemble(
        inner: Arc<dyn Channel>,
        cfg: &dyn HasReplyPacing,
        retired: Option<CancellationToken>,
    ) -> Arc<dyn Channel> {
        let interval = cfg.reply_min_interval_secs();
        Arc::new(Self {
            inner,
            retired,
            pacing: (interval != 0).then(|| Pacing {
                min_interval: Duration::from_secs(interval),
                queue_depth: usize::from(match cfg.reply_queue_depth_max() {
                    0 => DEFAULT_REPLY_QUEUE_DEPTH,
                    depth => depth,
                }),
                recipients: Arc::new(Mutex::new(RecipientMap::new())),
            }),
        })
    }

    async fn active<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        while_active(self.retired.as_ref(), operation).await
    }

    async fn paced_dispatch(&self, pacing: &Pacing, op: PacedOp) -> Result<()> {
        let recipient_key = op.recipient().to_string();

        let (immediate, awaited) = {
            let mut map = pacing.recipients.lock().await;
            if self
                .retired
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                anyhow::bail!("channel listener retired");
            }
            map.evict_if_over_cap();
            let now = Instant::now();
            let touch = map.touch();
            let state = map
                .inner
                .entry(recipient_key.clone())
                .or_insert(RecipientState {
                    next_allowed_at: now,
                    queue: VecDeque::new(),
                    worker_running: false,
                    in_flight: Weak::new(),
                    last_touched: touch,
                });
            state.last_touched = touch;

            // A cancelled poll no longer needs a slot. Scan only on pressure.
            if state.queue.len() >= pacing.queue_depth {
                state.queue.retain(|pending| !pending.is_cancelled_poll());
            }

            let ready = state.queue.is_empty()
                && !state.worker_running
                && !state.in_flight()
                && now >= state.next_allowed_at;
            if ready && !matches!(op, PacedOp::SendPoll(_)) {
                state.next_allowed_at = now + pacing.min_interval;
                let dispatching = Arc::new(());
                state.in_flight = Arc::downgrade(&dispatching);
                (Some((op, dispatching)), None)
            } else if state.queue.len() >= pacing.queue_depth {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject,)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "channel_alias": self.inner.alias(),
                            "recipient": redact_recipient(&recipient_key),
                            "queue_depth": state.queue.len(),
                            "queue_max": pacing.queue_depth,
                            "dropped_chars": op.payload_chars(),
                        })),
                    "paced channel queue full: dropping newest outbound message"
                );
                // The poll tool treats Ok as confirmation that the poll was posted.
                if matches!(op, PacedOp::SendPoll(_)) {
                    anyhow::bail!("paced channel queue full: native poll was not sent");
                }
                (None, None)
            } else {
                let (tx, rx) = oneshot::channel();
                let pending = PendingSend { op, reply: tx };
                // The worker owns even a ready poll so dropping its caller
                // during delivery cannot strand the recipient. Hand it to the
                // worker directly, preserving the queue slots for waiters.
                let first = if ready {
                    Some(pending)
                } else {
                    state.queue.push_back(pending);
                    None
                };
                if !state.worker_running {
                    state.worker_running = true;
                    self.spawn_drain_worker(pacing, recipient_key.clone(), first);
                }
                (None, Some(rx))
            }
        };

        if let Some((op, dispatching)) = immediate {
            let result = self.active(op.dispatch(&self.inner)).await;
            // Clear the in-flight marker under the lock. Sends that arrived
            // during this dispatch enqueued behind it (the `in_flight` gate);
            // hand them to a drain worker so they still observe the floor.
            let spawn = {
                let mut map = pacing.recipients.lock().await;
                if let Some(state) = map.inner.get_mut(&recipient_key) {
                    state.in_flight = Weak::new();
                    let needs_worker = !state.queue.is_empty() && !state.worker_running;
                    if needs_worker {
                        state.worker_running = true;
                    }
                    needs_worker
                } else {
                    false
                }
            };
            drop(dispatching);
            if spawn {
                self.spawn_drain_worker(pacing, recipient_key, None);
            }
            return result;
        }
        if let Some(rx) = awaited {
            return rx.await.unwrap_or_else(|_| {
                Err(anyhow::Error::msg(
                    "paced channel worker dropped before send completed",
                ))
            });
        }
        Ok(())
    }

    /// Spawn the worker that drains a recipient's queue at the floor rate.
    /// One worker per recipient — re-entry is prevented by the
    /// `worker_running` flag held under the same lock that enqueues.
    fn spawn_drain_worker(
        &self,
        pacing: &Pacing,
        recipient: String,
        mut first: Option<PendingSend>,
    ) {
        let recipients = Arc::clone(&pacing.recipients);
        let inner = Arc::clone(&self.inner);
        let min_interval = pacing.min_interval;
        let retired = self.retired.clone();
        zeroclaw_spawn::spawn!(async move {
            loop {
                let PendingSend { op, reply } = {
                    let mut map = recipients.lock().await;
                    if retired
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        // Drop all queued operations and release their waiters
                        // immediately, even if this recipient has a long floor.
                        map.inner.remove(&recipient);
                        return;
                    }
                    let Some(state) = map.inner.get_mut(&recipient) else {
                        return;
                    };
                    let now = Instant::now();
                    let deadline = state.next_allowed_at;
                    if (first.is_some() || !state.queue.is_empty()) && now < deadline {
                        drop(map);
                        if let Some(token) = &retired {
                            tokio::select! {
                                () = token.cancelled() => {}
                                () = tokio::time::sleep_until(deadline) => {}
                            }
                        } else {
                            tokio::time::sleep_until(deadline).await;
                        }
                        continue;
                    }
                    let Some(pending) = first.take().or_else(|| state.queue.pop_front()) else {
                        state.worker_running = false;
                        return;
                    };
                    if pending.is_cancelled_poll() {
                        continue;
                    }
                    state.next_allowed_at = now + min_interval;
                    pending
                };
                let result = while_active(retired.as_ref(), op.dispatch(&inner)).await;
                let _ = reply.send(result);
            }
        });
    }
}

/// Cancellation wins over a ready operation. Dropping an in-flight future
/// stops further local work, but cannot retract an already delivered request.
async fn while_active<T>(
    retired: Option<&CancellationToken>,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let Some(token) = retired else {
        return operation.await;
    };
    tokio::select! {
        biased;
        () = token.cancelled() => Err(anyhow::Error::msg("channel listener retired")),
        result = operation => result,
    }
}

/// Redact a recipient identifier for log surfaces. The privacy contract
/// forbids raw JIDs / phones / user IDs in production logs; the redaction
/// preserves the channel-alias-scoped shape (length + first/last char) so
/// operators can still correlate dropped sends to recipient cohorts.
fn redact_recipient(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 2 {
        return "***".to_string();
    }
    let first = chars.first().copied().unwrap_or('*');
    let last = chars.last().copied().unwrap_or('*');
    format!("{first}***{last}<len={}>", chars.len())
}

#[async_trait]
impl Channel for PacedChannel {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        let Some(pacing) = &self.pacing else {
            return self.active(self.inner.send(message)).await;
        };
        self.paced_dispatch(pacing, PacedOp::Send(message.clone()))
            .await
    }

    async fn send_final(&self, message: &SendMessage) -> Result<()> {
        let Some(pacing) = &self.pacing else {
            return self.active(self.inner.send_final(message)).await;
        };
        self.paced_dispatch(pacing, PacedOp::SendFinal(message.clone()))
            .await
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
        // Once started, the supervisor owns cancellation and cleanup grace.
        if self
            .retired
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            anyhow::bail!("channel listener retired");
        }
        self.inner.listen(tx).await
    }

    async fn health_check(&self) -> bool {
        self.active(async { Ok(self.inner.health_check().await) })
            .await
            .unwrap_or(false)
    }

    fn self_handle(&self) -> Option<String> {
        self.inner.self_handle()
    }

    fn self_addressed_mention(&self) -> Option<String> {
        self.inner.self_addressed_mention()
    }

    fn is_direct_message(&self, msg: &ChannelMessage) -> bool {
        self.inner.is_direct_message(msg)
    }

    fn supports_outbound_send(&self) -> bool {
        !self
            .retired
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            && self.inner.supports_outbound_send()
    }

    /// The picker is an interactive control surface, not paced outbound
    /// traffic. Without this forward the trait default's `Ok(false)` would
    /// silently swallow the picker whenever pacing wraps the channel.
    async fn present_model_picker(&self, request: &ChannelModelPickerRequest) -> Result<bool> {
        self.active(self.inner.present_model_picker(request)).await
    }

    /// Forward the inner channel's passive observation.
    ///
    /// Without this the trait default (`None`) answers for the wrapper, and a
    /// supervisor reads "no signal" for a channel that does have one. Pacing is
    /// a delivery concern; it says nothing about whether the listener is
    /// reaching the service.
    fn listener_health(&self) -> Option<zeroclaw_api::channel::ListenerHealth> {
        if self
            .retired
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Some(zeroclaw_api::channel::ListenerHealth::Unhealthy);
        }
        self.inner.listener_health()
    }

    async fn start_typing(&self, recipient: &str) -> Result<()> {
        self.active(self.inner.start_typing(recipient)).await
    }

    fn set_cancel_token(&self, token: CancellationToken) {
        self.inner.set_cancel_token(token);
    }

    fn uses_cancel_token(&self) -> bool {
        self.inner.uses_cancel_token()
    }

    async fn stop_typing(&self, recipient: &str) -> Result<()> {
        // Keep local cleanup available after retirement. Telegram aborts the
        // recurring indication task here, and Slack has no task to stop.
        self.inner.stop_typing(recipient).await
    }

    fn supports_draft_updates(&self) -> bool {
        self.inner.supports_draft_updates()
    }

    fn supports_multi_message_streaming(&self) -> bool {
        self.inner.supports_multi_message_streaming()
    }

    fn supports_turn_flush_narration(&self) -> bool {
        self.inner.supports_turn_flush_narration()
    }

    fn multi_message_delay_ms(&self) -> u64 {
        self.inner.multi_message_delay_ms()
    }

    async fn multi_message_confirmed_offset(&self, recipient: &str, message_id: &str) -> usize {
        self.inner
            .multi_message_confirmed_offset(recipient, message_id)
            .await
    }

    async fn send_draft(&self, message: &SendMessage) -> Result<Option<String>> {
        // Drafts are streaming UX, not final outbound replies — pacing
        // them would freeze the live preview. Forward unchanged.
        self.active(self.inner.send_draft(message)).await
    }

    async fn update_draft(&self, recipient: &str, message_id: &str, text: &str) -> Result<()> {
        self.active(self.inner.update_draft(recipient, message_id, text))
            .await
    }

    async fn update_draft_progress(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        self.active(
            self.inner
                .update_draft_progress(recipient, message_id, text),
        )
        .await
    }

    async fn update_draft_progress_batch(
        &self,
        recipient: &str,
        message_id: &str,
        texts: &[String],
    ) -> Result<()> {
        self.active(
            self.inner
                .update_draft_progress_batch(recipient, message_id, texts),
        )
        .await
    }

    async fn update_typed_draft_progress_batch(
        &self,
        recipient: &str,
        message_id: &str,
        progress: &[DraftProgress],
    ) -> Result<()> {
        // Draft progress bypasses outbound reply pacing, but source identity
        // must survive this wrapper for channels that coalesce by semantic kind.
        self.active(
            self.inner
                .update_typed_draft_progress_batch(recipient, message_id, progress),
        )
        .await
    }

    async fn update_draft_lifecycle(
        &self,
        recipient: &str,
        message_id: &str,
        event: ProgressEvent,
    ) -> Result<()> {
        self.active(
            self.inner
                .update_draft_lifecycle(recipient, message_id, event),
        )
        .await
    }

    async fn flush_draft_turn(&self, recipient: &str, message_id: &str, text: &str) -> Result<()> {
        self.active(self.inner.flush_draft_turn(recipient, message_id, text))
            .await
    }

    async fn discard_draft_turn(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        self.active(self.inner.discard_draft_turn(recipient, message_id, text))
            .await
    }

    async fn finalize_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
        suppress_voice: bool,
    ) -> Result<()> {
        let Some(pacing) = &self.pacing else {
            return self
                .active(
                    self.inner
                        .finalize_draft(recipient, message_id, text, suppress_voice),
                )
                .await;
        };
        self.paced_dispatch(
            pacing,
            PacedOp::FinalizeDraft {
                recipient: recipient.to_string(),
                message_id: message_id.to_string(),
                text: text.to_string(),
                suppress_voice,
            },
        )
        .await
    }

    async fn cancel_draft(&self, recipient: &str, message_id: &str) -> Result<()> {
        self.active(self.inner.cancel_draft(recipient, message_id))
            .await
    }

    async fn add_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        self.active(self.inner.add_reaction(channel_id, message_id, emoji))
            .await
    }

    async fn remove_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        self.active(self.inner.remove_reaction(channel_id, message_id, emoji))
            .await
    }

    async fn pin_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        self.active(self.inner.pin_message(channel_id, message_id))
            .await
    }

    async fn unpin_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        self.active(self.inner.unpin_message(channel_id, message_id))
            .await
    }

    async fn redact_message(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: Option<String>,
    ) -> Result<()> {
        self.active(self.inner.redact_message(channel_id, message_id, reason))
            .await
    }

    async fn create_room(&self, options: &RoomCreationOptions) -> Result<String> {
        self.active(self.inner.create_room(options)).await
    }

    async fn invite_user(&self, room_id: &str, user_id: &str) -> Result<()> {
        self.active(self.inner.invite_user(room_id, user_id)).await
    }

    fn supports_native_polls(&self) -> bool {
        self.inner.supports_native_polls()
    }

    async fn send_poll(&self, poll: &PollRequest) -> Result<()> {
        let Some(pacing) = self
            .pacing
            .as_ref()
            .filter(|_| self.inner.supports_native_polls())
        else {
            return self.active(self.inner.send_poll(poll)).await;
        };
        self.paced_dispatch(pacing, PacedOp::SendPoll(poll.clone()))
            .await
    }

    /// Must be forwarded explicitly: the trait default returns `None`, so
    /// without this every channel wrapped here would report that it supplies no
    /// room context, no matter what the inner channel knows. Pacing concerns
    /// outbound sends only and has no opinion about a room's description.
    fn room_context(&self, room_id: &str) -> Option<zeroclaw_api::channel::ChannelRoomContext> {
        self.inner.room_context(room_id)
    }

    async fn request_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> Result<Option<ChannelApprovalResponse>> {
        self.active(self.inner.request_approval(recipient, request))
            .await
    }

    /// Must be forwarded explicitly: without this the trait default would call
    /// [`Channel::request_approval`] on the *wrapper* and relabel the inner
    /// channel's synthesized timeout deny as an operator decision.
    async fn request_approval_attributed(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
        self.active(self.inner.request_approval_attributed(recipient, request))
            .await
    }

    async fn request_approval_attributed_with_timeout(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
        timeout: Duration,
    ) -> Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
        self.active(
            self.inner
                .request_approval_attributed_with_timeout(recipient, request, timeout),
        )
        .await
    }

    async fn request_choice(
        &self,
        question: &str,
        choices: &[String],
        timeout: Duration,
    ) -> Result<Option<String>> {
        self.active(self.inner.request_choice(question, choices, timeout))
            .await
    }

    async fn request_multi_choice(
        &self,
        question: &str,
        choices: &[String],
        min_items: usize,
        max_items: usize,
        timeout: Duration,
    ) -> Result<Option<Vec<String>>> {
        self.active(
            self.inner
                .request_multi_choice(question, choices, min_items, max_items, timeout),
        )
        .await
    }

    fn supports_free_form_ask(&self) -> bool {
        self.inner.supports_free_form_ask()
    }

    /// A question waits for a person, so it is not paced, like `request_choice`.
    fn supports_request_answer(&self) -> bool {
        self.inner.supports_request_answer()
    }

    async fn request_answer(
        &self,
        question: &str,
        choices: &[String],
        timeout: Duration,
    ) -> Result<zeroclaw_api::channel::AskOutcome> {
        self.active(self.inner.request_answer(question, choices, timeout))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zeroclaw_api::channel::DraftProgressKind;

    /// Minimal `HasReplyPacing` for tests so we can construct pacing
    /// configs without dragging a full `*Config` literal into every
    /// case. Mirrors the production trait shape exactly.
    pub(super) struct PacingFixture {
        pub(super) interval_secs: u64,
        pub(super) depth: u16,
    }
    impl HasReplyPacing for PacingFixture {
        fn reply_min_interval_secs(&self) -> u64 {
            self.interval_secs
        }
        fn reply_queue_depth_max(&self) -> u16 {
            self.depth
        }
    }

    struct CountingChannel {
        sends: AtomicUsize,
        final_sends: AtomicUsize,
        finalize_drafts: AtomicUsize,
    }

    impl Attributable for CountingChannel {
        fn role(&self) -> Role {
            // Reuse an existing channel kind for testing only.
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Cli)
        }
        fn alias(&self) -> &str {
            "counting"
        }
    }

    #[async_trait]
    impl Channel for CountingChannel {
        fn name(&self) -> &str {
            "counting"
        }
        async fn send(&self, _message: &SendMessage) -> Result<()> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn send_final(&self, _message: &SendMessage) -> Result<()> {
            self.final_sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
        fn supports_draft_updates(&self) -> bool {
            true
        }
        async fn finalize_draft(
            &self,
            _recipient: &str,
            _message_id: &str,
            _text: &str,
            _suppress_voice: bool,
        ) -> Result<()> {
            self.finalize_drafts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct BatchProgressChannel {
        progress_updates: AtomicUsize,
        batch_updates: AtomicUsize,
        typed_batch_updates: AtomicUsize,
        typed_kinds: std::sync::Mutex<Vec<DraftProgressKind>>,
    }

    impl Attributable for BatchProgressChannel {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Matrix)
        }
        fn alias(&self) -> &str {
            "batch-progress"
        }
    }

    #[async_trait]
    impl Channel for BatchProgressChannel {
        fn name(&self) -> &str {
            "batch-progress"
        }
        async fn send(&self, _message: &SendMessage) -> Result<()> {
            Ok(())
        }
        async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
        async fn update_draft_progress(
            &self,
            _recipient: &str,
            _message_id: &str,
            _text: &str,
        ) -> Result<()> {
            self.progress_updates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn update_draft_progress_batch(
            &self,
            _recipient: &str,
            _message_id: &str,
            _texts: &[String],
        ) -> Result<()> {
            self.batch_updates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn update_typed_draft_progress_batch(
            &self,
            _recipient: &str,
            _message_id: &str,
            progress: &[DraftProgress],
        ) -> Result<()> {
            self.typed_batch_updates.fetch_add(1, Ordering::SeqCst);
            // Capture only the semantic contract under test; display text is
            // independently covered by the legacy batch delegation test.
            *self.typed_kinds.lock().expect("typed kinds lock") =
                progress.iter().map(|entry| entry.kind).collect();
            Ok(())
        }
    }

    #[derive(Default)]
    struct PollGate {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[derive(Default)]
    struct RoomManagementChannel {
        creates: AtomicUsize,
        invites: AtomicUsize,
        sends: AtomicUsize,
        polls: AtomicUsize,
        reject_polls: bool,
        poll_gate: Option<PollGate>,
    }

    impl Attributable for RoomManagementChannel {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Matrix)
        }
        fn alias(&self) -> &str {
            "room-management"
        }
    }

    #[async_trait]
    impl Channel for RoomManagementChannel {
        fn name(&self) -> &str {
            "room-management"
        }
        async fn send(&self, _message: &SendMessage) -> Result<()> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
        async fn create_room(&self, options: &RoomCreationOptions) -> Result<String> {
            assert_eq!(options.name.as_deref(), Some("ops"));
            self.creates.fetch_add(1, Ordering::SeqCst);
            Ok("!ops:example.org".to_string())
        }
        async fn invite_user(&self, room_id: &str, user_id: &str) -> Result<()> {
            assert_eq!(room_id, "!ops:example.org");
            assert_eq!(user_id, "@alice:example.org");
            self.invites.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn supports_native_polls(&self) -> bool {
            true
        }
        async fn send_poll(&self, poll: &zeroclaw_api::channel::PollRequest) -> Result<()> {
            assert_eq!(poll.question, "Which tasting slot?");
            if let Some(gate) = &self.poll_gate {
                gate.started.notify_one();
                gate.release.notified().await;
            }
            self.polls.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!self.reject_polls, "inner channel rejected the poll");
            Ok(())
        }
    }

    #[tokio::test]
    async fn zero_interval_is_passthrough() {
        let inner = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let cfg = PacingFixture {
            interval_secs: 0,
            depth: 0,
        };
        let wrapped = PacedChannel::wrap(inner.clone(), &cfg);
        // wrap() returns the inner Arc unchanged when interval == 0 — no
        // wrapper allocated, no atomic overhead, the default config pays
        // nothing for pacing it never asked for.
        assert!(Arc::ptr_eq(&wrapped, &(inner as Arc<dyn Channel>)));
    }

    #[tokio::test(start_paused = true)]
    async fn supervised_retirement_interrupts_pacing_sleep_and_discards_the_queue() {
        let inner = Arc::new(RoomManagementChannel::default());
        let retired = CancellationToken::new();
        let sender = PacedChannel::wrap_supervised(
            inner.clone(),
            &PacingFixture {
                interval_secs: 3600,
                depth: 4,
            },
            retired.clone(),
        );
        let poll = tasting_poll();
        let message = SendMessage::new("queued", poll.recipient.clone());
        sender.send(&message).await.unwrap();
        let mut queued = sender.send(&message);
        let mut queued_poll = sender.send_poll(&poll);
        assert!(futures_util::poll!(&mut queued).is_pending());
        assert!(futures_util::poll!(&mut queued_poll).is_pending());
        tokio::task::yield_now().await;
        retired.cancel();
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(queued.await.is_err());
            assert!(queued_poll.await.is_err());
        })
        .await
        .unwrap();
        tokio::time::advance(Duration::from_secs(7200)).await;
        assert!(sender.send(&message).await.is_err());
        assert_eq!(inner.sends.load(Ordering::SeqCst), 1);
        assert_eq!(inner.polls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn supervised_zero_interval_revokes_old_handles_without_delaying_a_successor() {
        let inner = Arc::new(GatedChannel {
            calls: AtomicUsize::new(0),
            sends: AtomicUsize::new(0),
            gate: tokio::sync::Semaphore::new(0),
        });
        let root = CancellationToken::new();
        let old = root.child_token();
        let cfg = PacingFixture {
            interval_secs: 0,
            depth: 1,
        };
        let sender = PacedChannel::wrap_supervised(inner.clone(), &cfg, old.clone());
        let saved = sender.clone();
        let message = SendMessage::new("test", "fixture");
        let mut inflight = sender.send(&message);
        assert!(futures_util::poll!(&mut inflight).is_pending());
        old.cancel();
        // Both the operation and its retirement can now make progress.
        inner.gate.add_permits(1);
        assert!(inflight.await.is_err());
        assert!(!saved.supports_outbound_send());
        assert!(!saved.health_check().await);
        assert!(saved.send(&message).await.is_err());
        assert!(saved.send_final(&message).await.is_err());
        assert!(saved.send_draft(&message).await.is_err());
        assert!(
            saved
                .finalize_draft("fixture", "draft", "text", false)
                .await
                .is_err()
        );
        assert!(
            saved
                .add_reaction("fixture", "msg", "reaction")
                .await
                .is_err()
        );
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner.sends.load(Ordering::SeqCst), 0);
        let replacement = PacedChannel::wrap_supervised(inner.clone(), &cfg, root.child_token());
        replacement.send(&message).await.unwrap();
        assert_eq!(inner.sends.load(Ordering::SeqCst), 1);
        assert!(saved.send(&message).await.is_err());
        root.cancel();
        assert!(replacement.send(&message).await.is_err());
    }

    #[derive(Default)]
    struct SupervisedProbe {
        shutdown: std::sync::OnceLock<CancellationToken>,
        cleaned_up: AtomicUsize,
    }

    impl Attributable for SupervisedProbe {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Cli)
        }

        fn alias(&self) -> &str {
            "fixture"
        }
    }

    #[async_trait]
    impl Channel for SupervisedProbe {
        fn name(&self) -> &str {
            "probe"
        }

        fn self_handle(&self) -> Option<String> {
            Some("fixture".into())
        }

        fn self_addressed_mention(&self) -> Option<String> {
            Some("<@fixture>".into())
        }

        fn is_direct_message(&self, _: &ChannelMessage) -> bool {
            true
        }

        async fn send(&self, _: &SendMessage) -> Result<()> {
            Ok(())
        }

        fn set_cancel_token(&self, token: CancellationToken) {
            self.shutdown.set(token).unwrap();
        }

        fn uses_cancel_token(&self) -> bool {
            true
        }

        async fn listen(&self, _: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            self.shutdown.get().unwrap().cancelled().await;
            self.cleaned_up.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn request_approval_attributed(
            &self,
            _: &str,
            _: &ChannelApprovalRequest,
        ) -> Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            std::future::pending().await
        }

        async fn request_approval_attributed_with_timeout(
            &self,
            _: &str,
            _: &ChannelApprovalRequest,
            timeout: Duration,
        ) -> Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
            assert_eq!(timeout, Duration::from_secs(3));
            Ok(Some(
                zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    zeroclaw_api::channel::ApprovalSource::TimedOut,
                ),
            ))
        }
    }

    #[tokio::test]
    async fn supervised_retirement_preserves_identity_approval_provenance_and_listener_cleanup() {
        use zeroclaw_api::channel::ApprovalSource;
        let inner = Arc::new(SupervisedProbe::default());
        let token = CancellationToken::new();
        let sender = PacedChannel::wrap_supervised(
            inner.clone(),
            &PacingFixture {
                interval_secs: 0,
                depth: 0,
            },
            token.clone(),
        );
        let msg = ChannelMessage::new("id", "fixture", "", "text", "probe", 0);
        assert_eq!(
            sender.self_addressed_mention().as_deref(),
            Some("<@fixture>")
        );
        assert!(sender.drop_self_messages(&msg));
        assert!(sender.is_direct_message(&msg));
        assert!(sender.uses_cancel_token());
        sender.set_cancel_token(token.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut listening = sender.listen(tx.clone());
        assert!(futures_util::poll!(&mut listening).is_pending());

        let request = ChannelApprovalRequest {
            tool_name: "fixture".into(),
            arguments_summary: String::new(),
            raw_arguments: None,
            position: None,
        };
        let response = sender
            .request_approval_attributed_with_timeout("recipient", &request, Duration::from_secs(3))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.source, ApprovalSource::TimedOut);
        let mut waiting = sender.request_approval_attributed("recipient", &request);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        token.cancel();
        assert!(waiting.await.is_err());
        assert!(
            sender
                .request_approval("recipient", &request)
                .await
                .is_err()
        );
        listening.await.unwrap();
        assert_eq!(inner.cleaned_up.load(Ordering::SeqCst), 1);
        assert!(sender.listen(tx).await.is_err());
    }

    #[tokio::test]
    async fn first_send_records_recipient_state() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        // Use 1h to make the wait long enough that we can assert the
        // recipient row landed in the map without the test actually
        // sleeping. We never trigger a second send to the same peer,
        // so no real time elapses.
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 0,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        paced
            .send(&SendMessage::new("hello", "alice"))
            .await
            .unwrap();
        assert_eq!(
            counting.sends.load(Ordering::SeqCst),
            1,
            "first send to a recipient must forward immediately",
        );
    }

    #[tokio::test]
    async fn different_recipients_track_state_independently() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        // 1h interval again — we only ever send once per recipient, so
        // pacing never actually triggers a sleep on the immediate path.
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 0,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        paced
            .send(&SendMessage::new("hi alice", "alice"))
            .await
            .unwrap();
        paced
            .send(&SendMessage::new("hi bob", "bob"))
            .await
            .unwrap();
        assert_eq!(
            counting.sends.load(Ordering::SeqCst),
            2,
            "each recipient must dispatch on its own; alice's floor must not block bob's send",
        );
    }

    #[tokio::test]
    async fn small_interval_sleeps_long_enough_between_repeats() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        let cfg = PacingFixture {
            interval_secs: 1,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        paced
            .send(&SendMessage::new("first", "alice"))
            .await
            .unwrap();
        let t1 = Instant::now();
        paced
            .send(&SendMessage::new("second", "alice"))
            .await
            .unwrap();
        let elapsed = t1.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "second send to same recipient should wait ~min_interval; got {elapsed:?}",
        );
        assert_eq!(counting.sends.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn queue_overflow_drops_newest_and_warns() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        let cfg = PacingFixture {
            interval_secs: 1,
            depth: 2,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        // First send fires immediately and starts the floor (next allowed
        // ~1s out). It also takes no path through the queue, so the worker
        // is not yet spawned.
        paced
            .send(&SendMessage::new("first", "alice"))
            .await
            .unwrap();
        // Enqueue `a` and `b` by spawning the sends as tasks so they
        // actually drive the recipient state's `queue.push_back`. If we
        // just held them as un-polled futures the queue would stay empty
        // and the overflow path would never trigger.
        let paced_a = Arc::clone(&paced);
        let paced_b = Arc::clone(&paced);
        let h_a =
            zeroclaw_spawn::spawn!(
                async move { paced_a.send(&SendMessage::new("a", "alice")).await }
            );
        let h_b =
            zeroclaw_spawn::spawn!(
                async move { paced_b.send(&SendMessage::new("b", "alice")).await }
            );
        // Yield enough times for both spawned tasks to make it past the
        // lock acquire and into the queue. 50ms is well inside the 1s
        // pacing floor so the worker hasn't drained anything yet.
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The third lands while the queue is full → drop + WARN, returns Ok.
        paced
            .send(&SendMessage::new("overflow", "alice"))
            .await
            .unwrap();
        // Allow the workers to drain at the 1s floor.
        let (a, b) = tokio::join!(h_a, h_b);
        a.unwrap().unwrap();
        b.unwrap().unwrap();
        // 1 immediate + 2 queued = 3 dispatches; the overflow drop must not
        // have reached the inner channel.
        assert_eq!(
            counting.sends.load(Ordering::SeqCst),
            3,
            "queue overflow must drop the newest send before the inner channel sees it",
        );
    }

    #[tokio::test]
    async fn finalize_draft_dispatches_to_inner_finalize_not_send() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        // 1h floor: the first op fires immediately, so no real time elapses.
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        paced
            .finalize_draft("alice", "msg-1", "final text", false)
            .await
            .unwrap();
        // A draft finalization must edit the existing draft via the inner
        // channel's finalize_draft — routing it through send would post a new
        // message and leave the draft stale.
        assert_eq!(
            counting.finalize_drafts.load(Ordering::SeqCst),
            1,
            "finalize_draft must dispatch to inner.finalize_draft",
        );
        assert_eq!(
            counting.sends.load(Ordering::SeqCst),
            0,
            "finalize_draft must not be routed through inner.send",
        );
    }

    #[tokio::test]
    async fn final_response_dispatches_to_inner_send_final_not_send() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        paced
            .send_final(&SendMessage::new("final text", "alice"))
            .await
            .unwrap();

        assert_eq!(counting.final_sends.load(Ordering::SeqCst), 1);
        assert_eq!(
            counting.sends.load(Ordering::SeqCst),
            0,
            "final response policy must survive the pacing wrapper"
        );
    }

    #[tokio::test]
    async fn progress_batch_delegates_without_falling_back_to_individual_updates() {
        let batch_progress = Arc::new(BatchProgressChannel {
            progress_updates: AtomicUsize::new(0),
            batch_updates: AtomicUsize::new(0),
            typed_batch_updates: AtomicUsize::new(0),
            typed_kinds: std::sync::Mutex::new(Vec::new()),
        });
        let inner: Arc<dyn Channel> = batch_progress.clone();
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        let progress = vec!["tool started".to_string(), "tool completed".to_string()];

        paced
            .update_draft_progress_batch("alice", "msg-1", &progress)
            .await
            .unwrap();

        assert_eq!(batch_progress.batch_updates.load(Ordering::SeqCst), 1);
        assert_eq!(
            batch_progress.progress_updates.load(Ordering::SeqCst),
            0,
            "the pacing wrapper must retain an inner channel's coalesced progress batch",
        );
    }

    #[tokio::test]
    async fn typed_progress_batch_preserves_source_kind_through_pacing_wrapper() {
        let batch_progress = Arc::new(BatchProgressChannel {
            progress_updates: AtomicUsize::new(0),
            batch_updates: AtomicUsize::new(0),
            typed_batch_updates: AtomicUsize::new(0),
            typed_kinds: std::sync::Mutex::new(Vec::new()),
        });
        let inner: Arc<dyn Channel> = batch_progress.clone();
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        let progress = vec![
            DraftProgress::status("Thinking..."),
            DraftProgress::reasoning("Thinking..."),
        ];

        paced
            .update_typed_draft_progress_batch("alice", "msg-1", &progress)
            .await
            .unwrap();

        assert_eq!(batch_progress.typed_batch_updates.load(Ordering::SeqCst), 1);
        assert_eq!(batch_progress.batch_updates.load(Ordering::SeqCst), 0);
        assert_eq!(
            *batch_progress.typed_kinds.lock().expect("typed kinds lock"),
            vec![DraftProgressKind::Status, DraftProgressKind::Reasoning]
        );
    }

    #[tokio::test]
    async fn queued_finalize_draft_preserves_op_through_worker() {
        let counting = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let inner: Arc<dyn Channel> = counting.clone();
        let cfg = PacingFixture {
            interval_secs: 1,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        // First op fires immediately and starts the floor.
        paced
            .send(&SendMessage::new("first", "alice"))
            .await
            .unwrap();
        // Second op (a finalize) is queued behind the floor and drained by
        // the worker — it must still dispatch as a finalize, not a send.
        paced
            .finalize_draft("alice", "msg-1", "final text", false)
            .await
            .unwrap();
        assert_eq!(
            counting.finalize_drafts.load(Ordering::SeqCst),
            1,
            "queued finalize_draft must dispatch to inner.finalize_draft via the worker",
        );
        assert_eq!(
            counting.sends.load(Ordering::SeqCst),
            1,
            "only the first send should reach inner.send; the finalize must not",
        );
    }

    #[tokio::test]
    async fn room_management_forwards_to_inner_channel() {
        let counting = Arc::new(RoomManagementChannel::default());
        let inner: Arc<dyn Channel> = counting.clone();
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);

        let room_id = paced
            .create_room(&RoomCreationOptions {
                name: Some("ops".into()),
                ..RoomCreationOptions::default()
            })
            .await
            .unwrap();
        paced
            .invite_user(&room_id, "@alice:example.org")
            .await
            .unwrap();

        assert_eq!(counting.creates.load(Ordering::SeqCst), 1);
        assert_eq!(counting.invites.load(Ordering::SeqCst), 1);
    }

    /// A multi-message-streaming channel that reports a fixed nonzero
    /// confirmed-delivery offset, so the test can prove the paced wrapper
    /// forwards the query instead of falling back to the trait default of 0.
    struct ConfirmedOffsetChannel {
        confirmed_offset: usize,
    }

    impl Attributable for ConfirmedOffsetChannel {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Matrix)
        }
        fn alias(&self) -> &str {
            "confirmed-offset"
        }
    }

    #[async_trait]
    impl Channel for ConfirmedOffsetChannel {
        fn name(&self) -> &str {
            "confirmed-offset"
        }
        async fn send(&self, _message: &SendMessage) -> Result<()> {
            Ok(())
        }
        async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
        fn supports_multi_message_streaming(&self) -> bool {
            true
        }
        async fn multi_message_confirmed_offset(
            &self,
            _recipient: &str,
            _message_id: &str,
        ) -> usize {
            self.confirmed_offset
        }
    }

    #[tokio::test]
    async fn multi_message_confirmed_offset_forwards_to_inner_channel() {
        let inner: Arc<dyn Channel> = Arc::new(ConfirmedOffsetChannel {
            confirmed_offset: 42,
        });
        let cfg = PacingFixture {
            interval_secs: 3600,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);

        assert!(paced.supports_multi_message_streaming());
        assert_eq!(
            paced
                .multi_message_confirmed_offset("alice", "draft-1")
                .await,
            42,
            "paced wrapper must report the inner channel's confirmed offset, not the trait default of 0",
        );
    }

    /// Without the forwarding overrides the wrapper would report that no
    /// channel posts native polls, and every poll would silently become text.
    #[tokio::test]
    async fn native_polls_reach_the_inner_channel() {
        let counting = Arc::new(RoomManagementChannel::default());
        let inner: Arc<dyn Channel> = counting.clone();
        let paced = PacedChannel::wrap(
            inner,
            &PacingFixture {
                interval_secs: 3600,
                depth: 4,
            },
        );

        assert!(paced.supports_native_polls());
        paced
            .send_poll(&zeroclaw_api::channel::PollRequest::new(
                "15550001111",
                "Which tasting slot?",
                vec!["Friday".into(), "Saturday".into()],
            ))
            .await
            .expect("the inner channel accepts the poll");
        assert_eq!(counting.polls.load(Ordering::SeqCst), 1);
    }

    fn tasting_poll() -> PollRequest {
        PollRequest::new(
            "recipient",
            "Which tasting slot?",
            vec!["Friday".into(), "Saturday".into()],
        )
    }

    fn paced_poll_channel(inner: &Arc<RoomManagementChannel>, depth: u16) -> Arc<dyn Channel> {
        PacedChannel::wrap(
            inner.clone(),
            &PacingFixture {
                interval_secs: 1,
                depth,
            },
        )
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_queued_poll_frees_capacity_without_delaying_neighbors() {
        let inner = Arc::new(RoomManagementChannel::default());
        let paced = paced_poll_channel(&inner, 2);
        let poll = tasting_poll();
        let message = SendMessage::new("message", "recipient");
        paced.send(&message).await.unwrap();

        let mut cancelled = paced.send_poll(&poll);
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        let mut queued_message = paced.send(&message);
        assert!(futures_util::poll!(&mut queued_message).is_pending());
        drop(cancelled);
        // Unlike native polls, queued messages keep their delivery semantics
        // even if the sender stops waiting for the result.
        drop(queued_message);
        let mut live = paced.send_poll(&poll);
        assert!(
            futures_util::poll!(&mut live).is_pending(),
            "the cancelled poll must free its queue slot"
        );

        tokio::time::timeout(Duration::from_millis(2500), live)
            .await
            .expect("the live poll gets the slot after the message")
            .unwrap();
        assert_eq!(inner.sends.load(Ordering::SeqCst), 2);
        assert_eq!(inner.polls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_queued_poll_is_never_posted_and_leaves_the_recipient_idle() {
        let inner = Arc::new(RoomManagementChannel::default());
        let paced = paced_poll_channel(&inner, 1);
        let poll = tasting_poll();
        paced
            .send(&SendMessage::new("message", "recipient"))
            .await
            .unwrap();

        let mut queued = paced.send_poll(&poll);
        assert!(futures_util::poll!(&mut queued).is_pending());
        drop(queued);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(inner.polls.load(Ordering::SeqCst), 0);
        tokio::time::timeout(Duration::from_millis(100), paced.send_poll(&poll))
            .await
            .expect("cancellation must not reserve another pacing interval")
            .unwrap();
        assert_eq!(inner.polls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_caller_of_in_flight_first_poll_leaves_recipient_available() {
        let inner = Arc::new(RoomManagementChannel {
            poll_gate: Some(PollGate::default()),
            ..Default::default()
        });
        let paced = paced_poll_channel(&inner, 1);
        let poll = tasting_poll();
        let message = SendMessage::new("message", "recipient");
        let mut first = paced.send_poll(&poll);
        assert!(futures_util::poll!(&mut first).is_pending());
        let mut waiting = paced.send(&message);
        assert!(
            futures_util::poll!(&mut waiting).is_pending(),
            "the in-flight poll leaves the queue slot available"
        );
        assert!(
            paced
                .send_poll(&poll)
                .await
                .unwrap_err()
                .to_string()
                .contains("queue full")
        );

        let gate = inner.poll_gate.as_ref().unwrap();
        gate.started.notified().await;
        drop(first);
        gate.release.notify_one();
        waiting.await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            matches!(
                futures_util::poll!(paced.send(&message)),
                std::task::Poll::Ready(Ok(()))
            ),
            "a finished poll must release the recipient for an immediate send"
        );
        assert_eq!(inner.sends.load(Ordering::SeqCst), 2);
        assert_eq!(inner.polls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn native_poll_waits_behind_queued_message_and_returns_delivery_result() {
        let inner = Arc::new(RoomManagementChannel {
            reject_polls: true,
            ..Default::default()
        });
        let paced = paced_poll_channel(&inner, 2);
        let message = SendMessage::new("message", "recipient");
        let poll = tasting_poll();

        paced.send(&message).await.unwrap();
        let mut queued_message = paced.send(&message);
        assert!(futures_util::poll!(&mut queued_message).is_pending());
        let mut queued_poll = paced.send_poll(&poll);
        assert!(futures_util::poll!(&mut queued_poll).is_pending());

        // Both queue slots are occupied. A dropped poll must report failure.
        let dropped = paced.send_poll(&poll).await.unwrap_err();
        assert!(dropped.to_string().contains("queue full"));

        let before_floor = Duration::from_millis(999);
        assert!(
            tokio::time::timeout(before_floor, &mut queued_message)
                .await
                .is_err()
        );
        queued_message.await.unwrap();
        assert_eq!(inner.polls.load(Ordering::SeqCst), 0);
        assert!(
            tokio::time::timeout(before_floor, &mut queued_poll)
                .await
                .is_err()
        );
        assert_eq!(
            queued_poll.await.unwrap_err().to_string(),
            "inner channel rejected the poll"
        );
        assert_eq!(inner.polls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unsupported_polls_keep_the_inner_error_without_waiting_for_pacing() {
        let inner = Arc::new(CountingChannel {
            sends: AtomicUsize::new(0),
            final_sends: AtomicUsize::new(0),
            finalize_drafts: AtomicUsize::new(0),
        });
        let paced = PacedChannel::wrap(
            inner,
            &PacingFixture {
                interval_secs: 3600,
                depth: 1,
            },
        );
        paced
            .send(&SendMessage::new("message", "recipient"))
            .await
            .unwrap();
        let poll = zeroclaw_api::channel::PollRequest::new("recipient", "Question?", vec![]);
        assert!(!paced.supports_native_polls());
        let result = futures_util::poll!(paced.send_poll(&poll));
        assert!(
            matches!(result, std::task::Poll::Ready(Err(error)) if error.to_string() == "channel does not support native polls")
        );
    }

    /// A channel whose `send` blocks until the test releases a gate, so the
    /// test can hold an immediate-path dispatch in flight and race a second
    /// send against it.
    struct GatedChannel {
        /// Calls into `send`, counted before the gate.
        calls: AtomicUsize,
        sends: AtomicUsize,
        gate: tokio::sync::Semaphore,
    }

    impl Attributable for GatedChannel {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Cli)
        }
        fn alias(&self) -> &str {
            "gated"
        }
    }

    #[async_trait]
    impl Channel for GatedChannel {
        fn name(&self) -> &str {
            "gated"
        }
        async fn send(&self, _message: &SendMessage) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            // Block until the test grants a permit, then count the send.
            let permit = self.gate.acquire().await.unwrap();
            permit.forget();
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_immediate_send_forces_concurrent_send_to_enqueue() {
        let gated = Arc::new(GatedChannel {
            calls: AtomicUsize::new(0),
            sends: AtomicUsize::new(0),
            gate: tokio::sync::Semaphore::new(0),
        });
        let inner: Arc<dyn Channel> = gated.clone();
        let cfg = PacingFixture {
            interval_secs: 1,
            depth: 4,
        };
        let paced = PacedChannel::wrap(inner, &cfg);
        let paced_a = Arc::clone(&paced);

        // Send A takes the immediate path and blocks inside inner.send.
        let a = zeroclaw_spawn::spawn!(async move {
            paced_a.send(&SendMessage::new("a", "alice")).await.unwrap();
        });
        // Let A park inside inner.send and the 1 s floor pass, so only the
        // `in_flight` marker, not the floor, can keep B off the immediate path.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(gated.calls.load(Ordering::SeqCst), 1, "A is in flight");

        // B arrives while A is in flight. Polled once, before its drain worker
        // can run, it must have enqueued rather than called the inner channel.
        let message_b = SendMessage::new("b", "alice");
        let mut b = paced.send(&message_b);
        assert!(futures_util::poll!(&mut b).is_pending());
        assert_eq!(
            gated.calls.load(Ordering::SeqCst),
            1,
            "B must enqueue behind the in-flight A, not take a second immediate path",
        );

        // Release both permits and verify that both sends complete.
        gated.gate.add_permits(2);
        a.await.unwrap();
        b.await.unwrap();
        assert_eq!(
            gated.sends.load(Ordering::SeqCst),
            2,
            "both sends eventually dispatch exactly once each",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_immediate_send_leaves_the_recipient_available() {
        let gated = Arc::new(GatedChannel {
            calls: AtomicUsize::new(0),
            sends: AtomicUsize::new(0),
            gate: tokio::sync::Semaphore::new(0),
        });
        let inner: Arc<dyn Channel> = gated.clone();
        let paced = PacedChannel::wrap(
            inner,
            &PacingFixture {
                interval_secs: 1,
                depth: 4,
            },
        );
        let message = SendMessage::new("notice", "alice");

        // The caller stops waiting while the immediate dispatch is still inside
        // inner.send, as the orchestrator's notice timeout does.
        assert!(
            tokio::time::timeout(Duration::from_secs(30), paced.send(&message))
                .await
                .is_err()
        );

        gated.gate.add_permits(1);
        assert!(
            matches!(
                futures_util::poll!(paced.send(&message)),
                std::task::Poll::Ready(Ok(()))
            ),
            "a dropped send must not leave the recipient marked in flight"
        );
        assert_eq!(gated.sends.load(Ordering::SeqCst), 1);
    }
}

/// The wrapper must not swallow capabilities the inner channel implements.
///
/// `PacedChannel` wraps every registered channel, so any `Channel` method it
/// forgets to forward silently falls back to the trait default for the whole
/// deployment. That is how `room_context` shipped broken: Mattermost
/// implemented it, the wrapper did not forward it, and the runtime saw the
/// default `None` with nothing logged and nothing failing.
#[cfg(test)]
mod forwarding_tests {
    use super::tests::PacingFixture;
    use super::*;
    use zeroclaw_api::channel::{AskOutcome, ChannelRoomContext};

    struct ContextChannel;

    impl Attributable for ContextChannel {
        fn role(&self) -> Role {
            Role::Channel(zeroclaw_api::attribution::ChannelKind::Cli)
        }
        fn alias(&self) -> &str {
            "context"
        }
    }

    #[async_trait]
    impl Channel for ContextChannel {
        fn name(&self) -> &str {
            "context"
        }
        async fn send(&self, _message: &SendMessage) -> Result<()> {
            Ok(())
        }
        async fn listen(&self, _tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
            Ok(())
        }
        fn room_context(&self, room_id: &str) -> Option<ChannelRoomContext> {
            (room_id == "room1").then(|| ChannelRoomContext {
                purpose: Some("Arch packaging".to_string()),
            })
        }
        fn supports_request_answer(&self) -> bool {
            true
        }
        async fn request_answer(
            &self,
            question: &str,
            choices: &[String],
            timeout: Duration,
        ) -> Result<AskOutcome> {
            Ok(AskOutcome::Answered(format!(
                "{question}|{}|{}",
                choices.join(","),
                timeout.as_secs()
            )))
        }
    }

    /// A non-zero interval is required: `wrap` deliberately returns the inner
    /// `Arc` unchanged when pacing is off, so a zero-interval fixture would
    /// test the inner channel directly and prove nothing about forwarding.
    fn paced(inner: ContextChannel) -> Arc<dyn Channel> {
        let cfg = PacingFixture {
            interval_secs: 1,
            depth: 4,
        };
        PacedChannel::wrap(Arc::new(inner), &cfg)
    }

    /// The inner channel's answer must survive the wrapper.
    #[test]
    fn room_context_is_forwarded_to_the_inner_channel() {
        let wrapped = paced(ContextChannel);
        assert_eq!(
            wrapped
                .room_context("room1")
                .and_then(|context| context.purpose)
                .as_deref(),
            Some("Arch packaging"),
            "the wrapper must not answer for the inner channel"
        );
    }

    /// And a genuine `None` must still be a `None`, so the test above cannot
    /// pass by the wrapper inventing context of its own.
    #[test]
    fn unknown_room_still_reports_no_context() {
        assert!(paced(ContextChannel).room_context("other").is_none());
    }

    #[tokio::test]
    async fn request_answer_is_forwarded_to_the_inner_channel() {
        let wrapped = paced(ContextChannel);
        assert!(wrapped.supports_request_answer());
        let outcome = wrapped
            .request_answer("Pick", &["A".to_string()], Duration::from_secs(7))
            .await
            .expect("the inner channel answers");
        assert_eq!(outcome, AskOutcome::Answered("Pick|A|7".to_string()));
    }
}

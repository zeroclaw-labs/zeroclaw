//! Trait abstraction for session persistence backends.

use crate::session_prompts::{SessionPrompt, SessionPromptSetOutcome};
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use std::sync::Arc;
use zeroclaw_api::model_provider::ChatMessage;

/// Opaque identity of the durable owner admitted for one primary turn.
///
/// The SQLite metadata row creates this fact. A reset rotates it, and deletion
/// removes it; a later session using the same key cannot inherit this handle.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionPromptOwner {
    pub(crate) session_key: String,
    pub(crate) incarnation: String,
}

impl SessionPromptOwner {
    /// Whether this owner was admitted for the caller's canonical session key.
    pub fn belongs_to(&self, session_key: &str) -> bool {
        self.session_key == session_key
    }
}

/// Ephemeral prompt-budget snapshot for the active primary turn.
///
/// The runtime/channel owner derives this immediately before the tool loop
/// from its complete host-authored prompt, before session attachments are
/// appended. It is advisory admission evidence only: final prompt assembly
/// remains the authoritative fail-closed guard because later turn state can
/// still change the host prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPromptBudget {
    host_prompt_chars: usize,
    max_system_prompt_chars: usize,
}

impl SessionPromptBudget {
    pub fn new(host_prompt_chars: usize, max_system_prompt_chars: usize) -> Self {
        Self {
            host_prompt_chars,
            max_system_prompt_chars,
        }
    }

    /// Whether one completely rendered attachment section fits the current
    /// primary-turn prompt. A zero limit is the existing unlimited setting.
    pub fn permits(&self, rendered_attachments: &str) -> bool {
        self.max_system_prompt_chars == 0
            || self
                .host_prompt_chars
                .saturating_add(if rendered_attachments.is_empty() {
                    0
                } else {
                    rendered_attachments.chars().count().saturating_add(2)
                })
                <= self.max_system_prompt_chars
    }
}

/// Durable storage and admission evidence for one primary turn.
pub struct SessionPromptTurn {
    /// The host's canonical backend. Tools reuse it instead of opening their own store.
    pub backend: Arc<dyn SessionBackend>,
    /// The durable owner captured at admission. Tools never reconstruct it.
    pub owner: Option<SessionPromptOwner>,
    /// Best-effort admission budget derived from the host prompt.
    pub budget: Option<SessionPromptBudget>,
}

tokio::task_local! {
    /// Auxiliary futures can inherit this context. Tool consumers must check
    /// `TOOL_LOOP_SESSION_PROMPTS_ALLOWED` before reading it.
    pub static TOOL_LOOP_SESSION_PROMPT_TURN: Option<SessionPromptTurn>;
}

impl SessionPromptTurn {
    /// Install the turn's context and the independent host capability gate.
    pub async fn scope<T>(
        allowed: bool,
        context: Option<Self>,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        TOOL_LOOP_SESSION_PROMPT_TURN
            .scope(
                context,
                zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.scope(allowed, future),
            )
            .await
    }
}

/// Metadata about a persisted session.
#[derive(Debug, Clone)]
pub struct SessionMetadata {
    /// Session key (e.g. `telegram_user123`).
    pub key: String,
    /// Optional human-readable name (e.g. `eyrie-commander-briefing`).
    /// Set by an explicit rename, and always preferred over `title`.
    pub name: Option<String>,
    /// Topic title generated from the conversation's opening turns, for
    /// sessions nobody has named. Written at most once per session by
    /// [`SessionBackend::set_generated_session_title`]; `None` until then
    /// and for backends that don't store one.
    pub title: Option<String>,
    /// When the session was first created.
    pub created_at: DateTime<Utc>,
    /// When the last message was appended.
    pub last_activity: DateTime<Utc>,
    /// Total number of messages in the session.
    pub message_count: usize,
    /// Alias of the agent that owned this session (HashMap key in
    /// `config.agents`). `None` for sessions persisted before per-agent
    /// attribution landed, or for backends that don't track it.
    pub agent_alias: Option<String>,
    /// Dotted ChannelRef the session belongs to (`<type>.<alias>`,
    /// e.g. `discord.clamps`). `None` for non-channel sessions (CLI,
    /// internal cron runs) or backends without routing columns.
    pub channel_id: Option<String>,
    /// Platform-side room / thread identifier (Discord channel id,
    /// Matrix room id, Slack thread ts, ...). `None` for direct messages
    /// or backends that don't track it.
    pub room_id: Option<String>,
    /// Inbound sender id verbatim (Discord username, phone number, ...).
    /// Not an FK — sessions can survive deletion of the upstream user.
    pub sender_id: Option<String>,
    /// Stable id of the authenticated principal that created the session
    /// (RFC 7141). `None` for sessions persisted before principal-keying
    /// landed, channel-originated sessions, or backends without the column.
    pub principal_id: Option<String>,
}

/// Structured routing context recorded alongside a session. Mirrors the
/// `ChannelMessage` fields the orchestrator uses to compose
/// `conversation_history_key` so the session row can be queried by
/// channel / room / sender without re-parsing the synthetic key.
#[derive(Debug, Clone, Default)]
pub struct SessionContext<'a> {
    /// `<type>.<alias>` ChannelRef (`discord.clamps`).
    pub channel_id: Option<&'a str>,
    /// Platform-side room / thread id.
    pub room_id: Option<&'a str>,
    /// Inbound sender id (channel-native username, phone, ...).
    pub sender_id: Option<&'a str>,
}

/// Query parameters for listing sessions.
#[derive(Debug, Clone, Default)]
pub struct SessionQuery {
    /// Keyword to search in session messages (FTS5 if available).
    pub keyword: Option<String>,
    /// Maximum number of sessions to return.
    pub limit: Option<usize>,
}

/// One persisted message with the optional `created_at` the backend
/// stamped on it. JSONL / in-memory backends return `None`; SQLite
/// returns the row's `created_at` column: the time that row was first
/// persisted, which survives transcript replacements that keep the row.
/// After a trim, identical repeated messages cannot be told apart, so a
/// retained row may carry the time of an earlier identical one.
#[derive(Debug, Clone)]
pub struct TimestampedMessage {
    pub message: ChatMessage,
    pub created_at: Option<DateTime<Utc>>,
}

/// Why an agent-scoped session operation was denied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwnershipDenial {
    /// The session is attributed to a different agent.
    ForeignAgent(String),
    /// The session is attributed to a channel not owned by the calling agent.
    ForeignChannel(String),
    /// The session exists but carries no trusted agent or channel attribution.
    Unattributed,
    /// The backend cannot make ownership and access one atomic operation.
    AtomicCheckUnavailable,
}

/// Result of an ownership-conditional session operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedSessionAccess<T> {
    /// Ownership matched and the operation completed.
    Granted(T),
    /// The session did not exist at the operation's linearization point.
    Missing,
    /// The session existed but the caller was not authorized to access it.
    Denied(SessionOwnershipDenial),
}

/// Evaluate trusted persisted ownership metadata against one agent's live
/// execution scope.
///
/// Agent attribution takes precedence over channel attribution, matching the
/// session-tool contract: a row explicitly owned by another agent is never
/// widened by a channel grant.
pub fn check_session_ownership(
    owner_agent: Option<&str>,
    owner_channel: Option<&str>,
    agent_alias: &str,
    channel_ids: &BTreeSet<String>,
) -> Result<(), SessionOwnershipDenial> {
    if let Some(owner) = owner_agent {
        return if owner == agent_alias {
            Ok(())
        } else {
            Err(SessionOwnershipDenial::ForeignAgent(owner.to_string()))
        };
    }

    if let Some(channel_id) = owner_channel {
        return if channel_ids.contains(channel_id) {
            Ok(())
        } else {
            Err(SessionOwnershipDenial::ForeignChannel(
                channel_id.to_string(),
            ))
        };
    }

    Err(SessionOwnershipDenial::Unattributed)
}

/// Synchronous live channel authority. The resolver retains its policy read
/// guard while invoking the effect. Backends call this only after acquiring
/// storage admission; callbacks must not acquire storage or cross an await.
pub type ChannelAuthority = dyn Fn(&mut dyn FnMut(&BTreeSet<String>)) + Send + Sync;

/// What one inbound turn may claim, resolved by a live policy reader after
/// storage admission so the decision and the write share one critical
/// section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionClaimGrant {
    /// Channel refs the calling agent currently owns. A transcript stamped
    /// with one of them and no agent may be claimed.
    pub channels: BTreeSet<String>,
    /// Whether an existing transcript that carries neither agent nor channel
    /// attribution may be adopted. Such transcripts predate ownership
    /// stamping on the channel path. A sole enabled agent is their only
    /// possible author, so it adopts them, exactly as it owns the legacy
    /// Discord archive. With several enabled agents nobody adopts
    /// implicitly; the operator attributes the transcript explicitly.
    pub adopt_unattributed: bool,
}

/// Synchronous live claim authority. The resolver retains its policy read
/// guard while invoking the effect with the caller's current grant, under
/// the same storage rules as [`ChannelAuthority`].
pub type SessionClaimAuthority = dyn Fn(&mut dyn FnMut(&SessionClaimGrant)) + Send + Sync;

/// Decide one inbound ownership claim.
///
/// `ownership` is `None` when no session exists (a new conversation may
/// always be created); otherwise it is the persisted `(agent, channel)`
/// attribution. Agent and channel ownership are judged exactly as
/// [`check_session_ownership`] does for reads. Only the unattributed case
/// can be widened, and only by the grant's `adopt_unattributed` bit.
pub fn decide_session_claim(
    ownership: Option<(Option<&str>, Option<&str>)>,
    agent_alias: &str,
    grant: &SessionClaimGrant,
) -> Result<(), SessionOwnershipDenial> {
    let Some((owner_agent, owner_channel)) = ownership else {
        return Ok(());
    };
    match check_session_ownership(owner_agent, owner_channel, agent_alias, &grant.channels) {
        Err(SessionOwnershipDenial::Unattributed) if grant.adopt_unattributed => Ok(()),
        decision => decision,
    }
}

/// Outcome of an ownership claim on a session key.
///
/// `Foreign` carries the persisted ownership refusal so callers can tell an
/// explicit other owner or foreign channel from a transcript that predates
/// attribution, and surface the matching remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwnerClaim {
    /// The session was absent or its trusted persisted ownership allowed the claim.
    Claimed,
    /// Persisted ownership refused the claim; nothing was written.
    Foreign(SessionOwnershipDenial),
}

/// One transcript write that a turn makes after claiming its session; see
/// [`SessionBackend::write_as_owner`].
#[derive(Debug, Clone)]
pub enum OwnedSessionWrite<'a> {
    /// Append one message.
    Append(&'a ChatMessage),
    /// Remove the last message.
    RemoveLast,
    /// Replace the transcript and its trim breadcrumb flag together, as
    /// [`SessionBackend::replace_conversation_state`] does.
    ReplaceConversationState {
        messages: &'a [ChatMessage],
        breadcrumb_present: bool,
    },
    /// Record the trim breadcrumb flag.
    SetTrimBreadcrumb(bool),
    /// Record routing context, as [`SessionBackend::set_session_context`] does.
    SetContext(SessionContext<'a>),
}

/// Admit a claimed turn's later write or read: `Granted` while `agent_alias`
/// is the persisted agent owner, `Missing` when the session is absent
/// (`ownership` is `None`), otherwise `Denied`. Unlike a claim, no channel
/// grant or adoption applies: the turn's claim recorded the agent.
pub(crate) fn check_claimed_owner(
    ownership: Option<(Option<&str>, Option<&str>)>,
    agent_alias: &str,
) -> std::io::Result<ScopedSessionAccess<()>> {
    if agent_alias.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "empty session owner",
        ));
    }
    let Some((owner_agent, owner_channel)) = ownership else {
        return Ok(ScopedSessionAccess::Missing);
    };
    let owner_agent = owner_agent.filter(|owner| !owner.is_empty());
    let owner_channel = owner_channel.filter(|channel| !channel.is_empty());
    if owner_agent == Some(agent_alias) {
        return Ok(ScopedSessionAccess::Granted(()));
    }
    Ok(ScopedSessionAccess::Denied(
        check_session_ownership(owner_agent, owner_channel, agent_alias, &BTreeSet::new())
            .err()
            .unwrap_or(SessionOwnershipDenial::Unattributed),
    ))
}

/// Make `write` with no ownership condition, through the backend's ordinary
/// operations. Returns whether it changed anything: for `RemoveLast`, whether
/// a message was removed; otherwise `true`.
pub fn apply_session_write<B: SessionBackend + ?Sized>(
    backend: &B,
    session_key: &str,
    write: OwnedSessionWrite<'_>,
) -> std::io::Result<bool> {
    match write {
        OwnedSessionWrite::Append(message) => backend.append(session_key, message).map(|()| true),
        OwnedSessionWrite::RemoveLast => backend.remove_last(session_key),
        OwnedSessionWrite::ReplaceConversationState {
            messages,
            breadcrumb_present,
        } => backend
            .replace_conversation_state(session_key, messages, breadcrumb_present)
            .map(|()| true),
        OwnedSessionWrite::SetTrimBreadcrumb(present) => backend
            .set_session_trim_breadcrumb(session_key, present)
            .map(|()| true),
        OwnedSessionWrite::SetContext(context) => backend
            .set_session_context(session_key, context)
            .map(|()| true),
    }
}

/// Outcome of an atomic ownership claim (`claim_session_agent_alias`).
///
/// The claim is a compare-and-set performed inside the backend's own lock so
/// that concurrent callers cannot both believe they own the session. This is
/// the fail-closed invariant used before any history load across persistent
/// RPC Chat and the gateway WebSocket handshake — replacing the previous
/// "get then set" pattern where a caller could overwrite the owner between
/// the read and the write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// The session had no recorded owner and this alias is now recorded as
    /// the owner (or the session already belonged to this alias).
    Claimed,
    /// The session is owned by a different alias; the caller must not load
    /// history. Carries the existing owner for the error message.
    Conflict(String),
    /// The session has no recorded owner but already carries transcript
    /// history. Ordinary `claim` must not adopt an existing ownerless
    /// transcript across agents — the first claimant would silently read
    /// another agent's history. Refusal is mandatory. The only path that
    /// may adopt such a session is the trusted migration CLI
    /// (`migrate session-ownership`), which uses the atomic
    /// `adopt_session_agent_alias` after operator preflight.
    NeedsMigration,
}

/// Outcome of an atomic migration adoption (`adopt_session_agent_alias`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptOutcome {
    /// The ownerless session was adopted by `alias` (atomically — only if the
    /// session had no owner; the WHERE-guarded write makes a lost update
    /// impossible even among concurrent adopters).
    Adopted,
    /// The session is owned by a different alias; adoption MUST NOT proceed —
    /// a concurrent transport claim was made after the session was collected
    /// as unowned. Carries the existing owner for the error message.
    Conflict(String),
    /// The session no longer exists (no metadata row and no message rows). The
    /// CLI must fail rather than insert a ghost row for a key that holds nothing.
    Missing,
}

/// A caller-owned, synchronous authority hold. Storage knows no runtime policy.
pub trait SessionEffectGuard {}
impl<T> SessionEffectGuard for T {}

pub type SessionEffectAuthorization<'a> =
    dyn Fn(Option<&str>) -> std::io::Result<Box<dyn SessionEffectGuard + 'a>> + 'a;

/// One currently present deletion candidate. A missing owner is distinct from
/// the absence of every candidate and must be authorized as a legacy row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDeletionCandidate {
    pub key: String,
    pub principal: Option<String>,
}

/// Authorize the complete observation under one current authority lease.
/// An empty slice means no durable candidate was observed.
pub type SessionDeletionAuthorization<'a> =
    dyn Fn(&[SessionDeletionCandidate]) -> std::io::Result<Box<dyn SessionEffectGuard + 'a>> + 'a;

/// An exact, non-creating observation of a possible durable deletion target.
/// Implementations retain their own opaque incarnation proof and compare the
/// complete candidate set before any authorized effect and before deletion.
pub trait SessionDeletionAdmission: Send + Sync {
    fn selected_key(&self) -> Option<&str>;
    fn principal(&self) -> Option<&str>;
    /// Whether the exact stored key identifies its live queue without
    /// a lossy storage normalization. Unknown backends must fail closed.
    fn queue_identity_is_exact(&self) -> bool {
        false
    }
    fn with_current(
        &self,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()>;
    /// Attempt the same observation without waiting for the store's mutation
    /// boundary. A caller composing two stores must release its first
    /// reservation on `WouldBlock` before retrying.
    fn try_with_current(
        &self,
        _authorize: &SessionDeletionAuthorization<'_>,
        _effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "nonblocking session deletion reservation unsupported",
        ))
    }
    fn delete(&self, authorize: &SessionDeletionAuthorization<'_>) -> std::io::Result<bool>;
    /// Attempt deletion without waiting for the mutation boundary.
    fn try_delete(&self, _authorize: &SessionDeletionAuthorization<'_>) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "nonblocking session deletion unsupported",
        ))
    }
}

/// Whether a candidate must match a stored name literally or may use the
/// backend's normal path lookup semantics.
#[derive(Clone, Copy)]
pub enum AppendKeyLookup {
    Listed,
    Addressed,
}

/// An existing transcript selected before a caller waits for its turn.
pub trait ExistingSessionAppend: Send + Sync {
    fn key(&self) -> &str;

    /// Append only to the original transcript, checking current ownership at
    /// commit. A missing or replaced transcript must never be created here.
    fn append(
        &self,
        message: &ChatMessage,
        authorize: &SessionEffectAuthorization<'_>,
        include_count: bool,
        committed: &mut dyn FnMut(),
    ) -> std::io::Result<Option<usize>>;

    /// Append to this admitted transcript only while it is still the same
    /// incarnation and `agent_alias` may write it under live channel authority.
    /// A replacement session that reused the key is `NotFound`, even when the
    /// same agent owns the replacement. Unsupported stores fail closed.
    fn append_with_authority(
        &self,
        _message: &ChatMessage,
        _agent_alias: &str,
        _authority: &ChannelAuthority,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        Ok(ScopedSessionAccess::Denied(
            SessionOwnershipDenial::AtomicCheckUnavailable,
        ))
    }
}

/// Outcome of a conditional stale-state settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleSettlement {
    /// The observed `running` row was cleared.
    Settled,
    /// The row already moved to another turn; nothing was written.
    Superseded,
    /// The backend cannot settle conditionally, so nothing was written.
    Unsupported,
}

/// Trait for session persistence backends shared across async tasks.
pub trait SessionBackend: Send + Sync {
    /// Select the first existing candidate and capture its identity together.
    fn admit_existing_append(
        self: Arc<Self>,
        _keys: &[&str],
        _lookup: AppendKeyLookup,
    ) -> std::io::Result<Option<Box<dyn ExistingSessionAppend>>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "existing session append admission unsupported",
        ))
    }

    /// Capture deletion identity without creating a missing session. Backends
    /// without a reliable conditional-deletion primitive fail closed.
    fn admit_session_deletion(
        self: Arc<Self>,
        _candidate_keys: &[&str],
        _authorize: &SessionDeletionAuthorization<'_>,
    ) -> std::io::Result<Box<dyn SessionDeletionAdmission>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "identity-bound session deletion unsupported",
        ))
    }
    /// Admit prompt access, creating an empty owner before its first message
    /// when necessary. Only a primary-turn/session admission may call this.
    fn admit_session_prompt_owner(
        &self,
        _session_key: &str,
    ) -> std::io::Result<SessionPromptOwner> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompt ownership requires SQLite persistence",
        ))
    }

    /// Admit an attachment owner after acquiring the storage mutation boundary.
    /// Hold the caller's current authority through creation and commit. The
    /// callback must not re-enter this backend; unsupported stores fail closed.
    fn admit_session_prompt_owner_authorized(
        &self,
        _session_key: &str,
        _authorize: &SessionEffectAuthorization<'_>,
    ) -> std::io::Result<SessionPromptOwner> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "guarded session prompt admission unsupported",
        ))
    }

    /// Persist an inbound message and capture its prompt owner atomically.
    fn append_with_session_prompt_owner(
        &self,
        _session_key: &str,
        _message: &ChatMessage,
    ) -> std::io::Result<SessionPromptOwner> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompt ownership requires SQLite persistence",
        ))
    }

    /// Persist an inbound message and capture its prompt owner in the same
    /// critical section as a check that `agent_alias` still owns the session.
    /// A later prompt read then names the conversation this write landed in,
    /// not a replacement that reused the key.
    fn append_as_owner_with_session_prompt_owner(
        &self,
        _session_key: &str,
        _agent_alias: &str,
        _message: &ChatMessage,
    ) -> std::io::Result<ScopedSessionAccess<SessionPromptOwner>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompt ownership requires SQLite persistence",
        ))
    }

    /// Read only while the originally admitted owner is still current.
    fn list_session_prompts_for_owner(
        &self,
        _owner: &SessionPromptOwner,
    ) -> std::io::Result<Vec<SessionPrompt>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompt ownership requires SQLite persistence",
        ))
    }

    /// Validate the admitted owner in the same transaction as the write.
    fn set_session_prompt_for_owner(
        &self,
        _owner: &SessionPromptOwner,
        _id: &str,
        _content: &str,
        _budget: Option<SessionPromptBudget>,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompt ownership requires SQLite persistence",
        ))
    }

    /// Delete only from the originally admitted owner, never its successor.
    fn delete_session_prompt_for_owner(
        &self,
        _owner: &SessionPromptOwner,
        _id: &str,
    ) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompt ownership requires SQLite persistence",
        ))
    }

    /// Inspect only the key's current incarnation for quiescent setup and tests.
    /// Turn callers must use `list_session_prompts_for_owner` to fence
    /// same-key successors against their originally admitted owner.
    fn list_session_prompts(&self, _session_key: &str) -> std::io::Result<Vec<SessionPrompt>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompts require SQLite persistence",
        ))
    }

    /// Set on the key's current incarnation; may create a missing owner for
    /// setup. Turn callers must use `set_session_prompt_for_owner`, never this
    /// unbound operation.
    fn set_session_prompt(
        &self,
        _session_key: &str,
        _id: &str,
        _content: &str,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompts require SQLite persistence",
        ))
    }

    /// Atomically validate a proposed attachment collection against the
    /// primary turn's best-effort budget before persisting it.
    ///
    /// SQLite is the only supported durable prompt backend. Backends that do
    /// not implement this operation must not silently skip budget admission.
    /// This setup operation uses the key's current incarnation: turn callers
    /// must use `set_session_prompt_for_owner` for incarnation fencing as well
    /// as budget.
    fn set_session_prompt_with_budget(
        &self,
        session_key: &str,
        id: &str,
        content: &str,
        budget: Option<SessionPromptBudget>,
    ) -> std::io::Result<SessionPromptSetOutcome> {
        if budget.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "session prompt budget admission requires SQLite persistence",
            ));
        }
        self.set_session_prompt(session_key, id, content)
    }

    /// Delete only from the key's current incarnation for quiescent setup and
    /// tests. Turn callers must use `delete_session_prompt_for_owner` so a
    /// successor remains untouched.
    fn delete_session_prompt(&self, _session_key: &str, _id: &str) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session prompts require SQLite persistence",
        ))
    }

    /// Reset history and session prompt attachments while retaining the session identity.
    fn reset_session(&self, session_key: &str) -> std::io::Result<usize> {
        self.clear_messages(session_key)
    }
    /// Load all messages for a session. Returns empty vec if session doesn't exist.
    fn load(&self, session_key: &str) -> Vec<ChatMessage>;

    /// Like `load`, but distinguishes an unreadable transcript from a genuinely
    /// missing/empty session. `Ok(vec)` is the verified durable transcript
    /// (empty means no session), `Err` means the transcript could not be read
    /// or parsed and must not be treated as empty. The default impl
    /// delegates to `load` and never errors; backends that can detect read
    /// failures (JSONL) override this so callers can fail closed instead of
    /// seeding a new-message-only cache over an existing transcript.
    fn try_load(&self, session_key: &str) -> std::io::Result<Vec<ChatMessage>> {
        Ok(self.load(session_key))
    }

    /// Same as `load`, but each row carries its persisted `created_at`
    /// when the backend has one. Default impl falls back to `load`
    /// without timestamps so non-SQLite backends keep working.
    fn load_with_timestamps(&self, session_key: &str) -> Vec<TimestampedMessage> {
        self.load(session_key)
            .into_iter()
            .map(|message| TimestampedMessage {
                message,
                created_at: None,
            })
            .collect()
    }

    /// Append a single message to a session.
    fn append(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<()>;

    /// Load a session only when its persisted ownership matches the supplied
    /// agent scope. Implementations must make the ownership predicate and load
    /// one backend-stable operation; a separate best-effort check is unsafe.
    fn load_if_owned(
        &self,
        _session_key: &str,
        _agent_alias: &str,
        _channel_ids: &BTreeSet<String>,
    ) -> std::io::Result<ScopedSessionAccess<Vec<ChatMessage>>> {
        Ok(ScopedSessionAccess::Denied(
            SessionOwnershipDenial::AtomicCheckUnavailable,
        ))
    }

    /// Append only when persisted ownership matches the supplied agent scope.
    /// Implementations must make the predicate and mutation one transaction or
    /// critical section so ownership cannot change between them.
    fn append_if_owned(
        &self,
        _session_key: &str,
        _message: &ChatMessage,
        _agent_alias: &str,
        _channel_ids: &BTreeSet<String>,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        Ok(ScopedSessionAccess::Denied(
            SessionOwnershipDenial::AtomicCheckUnavailable,
        ))
    }

    /// Resolve live policy under storage admission and retain it through access.
    fn load_with_authority(
        &self,
        _session_key: &str,
        _agent_alias: &str,
        _authority: &ChannelAuthority,
    ) -> std::io::Result<ScopedSessionAccess<Vec<ChatMessage>>> {
        Ok(ScopedSessionAccess::Denied(
            SessionOwnershipDenial::AtomicCheckUnavailable,
        ))
    }

    /// Resolve live policy under storage admission and retain it through access.
    fn append_with_authority(
        &self,
        _session_key: &str,
        _message: &ChatMessage,
        _agent_alias: &str,
        _authority: &ChannelAuthority,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        Ok(ScopedSessionAccess::Denied(
            SessionOwnershipDenial::AtomicCheckUnavailable,
        ))
    }

    /// Make one write of the conversation `agent_alias` claimed, in the same
    /// critical section as a check that `agent_alias` is still its persisted
    /// agent owner.
    ///
    /// A turn claims its session before it writes, but the session can be
    /// archived or deleted in between. An unconditional write would then
    /// recreate it with no owner, and a sole enabled agent adopts a session
    /// with no owner. So an absent session is first recorded as
    /// `agent_alias`'s again; `RemoveLast` on one is `Missing`. Any other
    /// persisted ownership refuses the write with `Denied`, and nothing is
    /// written. `Granted` carries what [`apply_session_write`] returns.
    ///
    /// The default makes the write unconditionally, which suits a backend
    /// that persists no ownership. Both persistent backends override it.
    fn write_as_owner(
        &self,
        session_key: &str,
        _agent_alias: &str,
        write: OwnedSessionWrite<'_>,
    ) -> std::io::Result<ScopedSessionAccess<bool>> {
        apply_session_write(self, session_key, write).map(ScopedSessionAccess::Granted)
    }

    /// Read the conversation `agent_alias` claimed, as strictly as
    /// [`try_load`](Self::try_load), in the same critical section as a check
    /// that `agent_alias` is still its persisted agent owner. An absent
    /// session is `Missing`; any other persisted ownership is `Denied`.
    ///
    /// The default reads unconditionally, which suits a backend that persists
    /// no ownership. Both persistent backends override it.
    fn try_load_as_owner(
        &self,
        session_key: &str,
        _agent_alias: &str,
    ) -> std::io::Result<ScopedSessionAccess<Vec<ChatMessage>>> {
        self.try_load(session_key).map(ScopedSessionAccess::Granted)
    }

    /// List metadata with the same persisted/live policy boundary as history.
    fn list_with_authority(
        &self,
        _agent_alias: &str,
        _authority: &ChannelAuthority,
    ) -> std::io::Result<Vec<SessionMetadata>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "session backend cannot atomically list scoped ownership",
        ))
    }

    /// Append `messages` as one exchange that is meant to land whole or not
    /// at all. The default appends one by one and, when one fails, takes the
    /// ones already written back with `remove_last`; it is best effort, and a
    /// backend whose own write can fail after changing the store should
    /// override this with a transaction. On `Err` the caller must not assume
    /// what the store holds: it reads the transcript back (`try_load`) to
    /// find out.
    fn append_exchange(&self, session_key: &str, messages: &[ChatMessage]) -> std::io::Result<()> {
        let mut written = 0;
        for message in messages {
            if let Err(error) = self.append(session_key, message) {
                while written > 0 && matches!(self.remove_last(session_key), Ok(true)) {
                    written -= 1;
                }
                return Err(error);
            }
            written += 1;
        }
        Ok(())
    }

    /// Whether `append_exchange` lands an exchange whole or not at all.
    /// Returning `true` is a promise: when `append_exchange` returns `Err`,
    /// nothing of the exchange was written, so a caller may skip reading the
    /// transcript back to find out what stayed. The default is `false`.
    fn append_exchange_is_atomic(&self) -> bool {
        false
    }

    /// Append an exchange only while `agent_alias` still owns the session.
    ///
    /// The default writes unconditionally, which suits a backend that persists
    /// no ownership. Persistent backends override it so the owner check and
    /// the exchange share one critical section. A store whose `append_exchange`
    /// is atomic keeps that promise here: a failure writes nothing, and the
    /// caller must not take messages back with `RemoveLast`.
    fn append_exchange_as_owner(
        &self,
        session_key: &str,
        _agent_alias: &str,
        messages: &[ChatMessage],
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        self.append_exchange(session_key, messages)
            .map(|()| ScopedSessionAccess::Granted(()))
    }

    /// Append under the storage mutation boundary, resolving its current owner
    /// there. Retain authorization through commit and the synchronous live-cache
    /// effect. Unsupported stores fail closed; `committed` must not reenter storage.
    fn append_authorized(
        &self,
        _session_key: &str,
        _message: &ChatMessage,
        _authorize: &SessionEffectAuthorization<'_>,
        _committed: &mut dyn FnMut(),
    ) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "guarded session append unsupported",
        ))
    }

    /// Rename an existing row under its mutation lock and current owner lease.
    fn set_session_name_authorized(
        &self,
        _session_key: &str,
        _name: &str,
        _authorize: &SessionEffectAuthorization<'_>,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "guarded session rename unsupported",
        ))
    }

    /// Remove the last message from a session. Returns `true` if a message was removed.
    fn remove_last(&self, session_key: &str) -> std::io::Result<bool>;

    /// Replace a session's entire durable transcript with `messages`. Used to
    /// keep the canonical stored history in sync with a caller-owned buffer
    /// that trimmed or rewrote turns in place (e.g. history-budget
    /// enforcement), rather than appending on top of a now-stale transcript.
    /// The default clears the session (`clear_messages`) and re-appends
    /// every message through the required `append` primitive, so every
    /// backend gets real replacement semantics — a backend that never
    /// overrides this does not silently drop the caller's authoritative
    /// trimmed history. It is O(n) calls and not atomic; backends with a
    /// native batch/transactional rewrite (JSONL, SQLite) override this.
    fn rewrite_messages(&self, session_key: &str, messages: &[ChatMessage]) -> std::io::Result<()> {
        self.clear_messages(session_key)?;
        for message in messages {
            self.append(session_key, message)?;
        }
        Ok(())
    }

    fn update_last(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        if self.remove_last(session_key)? {
            self.append(session_key, message)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// List all session keys.
    fn list_sessions(&self) -> Vec<String>;

    /// List sessions with metadata.
    fn list_sessions_with_metadata(&self) -> Vec<SessionMetadata> {
        // Default: construct metadata from messages (backends can override for efficiency)
        self.list_sessions()
            .into_iter()
            .map(|key| {
                let messages = self.load(&key);
                SessionMetadata {
                    key,
                    name: None,
                    title: None,
                    created_at: Utc::now(),
                    last_activity: Utc::now(),
                    message_count: messages.len(),
                    agent_alias: None,
                    channel_id: None,
                    room_id: None,
                    sender_id: None,
                    principal_id: None,
                }
            })
            .collect()
    }

    /// Compact a session file (remove duplicates/corruption). No-op by default.
    fn compact(&self, _session_key: &str) -> std::io::Result<()> {
        Ok(())
    }

    /// Remove sessions that haven't been active within the given TTL hours.
    fn cleanup_stale(&self, _ttl_hours: u32) -> std::io::Result<usize> {
        Ok(0)
    }

    /// Search sessions by keyword. Default returns empty (backends with FTS override).
    fn search(&self, _query: &SessionQuery) -> Vec<SessionMetadata> {
        Vec::new()
    }

    fn clear_messages(&self, session_key: &str) -> std::io::Result<usize> {
        let mut count = 0;
        while self.remove_last(session_key)? {
            count += 1;
        }
        Ok(count)
    }

    /// Delete all messages for a session. Returns `true` if the session existed.
    fn delete_session(&self, _session_key: &str) -> std::io::Result<bool> {
        Ok(false)
    }

    /// Delete every durable spelling owned by one logical session.
    ///
    /// Backends with transactional storage should override this operation so a
    /// failure leaves the whole key set intact. The default preserves the
    /// established behavior of non-transactional backends, which can only
    /// delete the individual files in order. Transactional backend decorators
    /// must forward this operation as well as `delete_session`; forwarding
    /// only the single-key method would silently weaken the atomic guarantee.
    fn delete_session_key_set(&self, session_keys: &[&str]) -> std::io::Result<bool> {
        let mut deleted = false;
        for session_key in session_keys {
            deleted |= self.delete_session(session_key)?;
        }
        Ok(deleted)
    }

    /// Delete a complete alias set, checking every existing owner's equality
    /// and current authority under the storage serialization boundary.
    /// Transactional stores retain the returned guard through one atomic
    /// commit, never a sequence of single-key commits. Non-transactional stores
    /// retain it through their established sequential cleanup, which may fail
    /// after partial deletion. Unsupported stores fail closed.
    fn delete_session_key_set_authorized(
        &self,
        _session_keys: &[&str],
        _expected_owner: Option<&str>,
        _authorize: &SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "guarded session key-set deletion unsupported",
        ))
    }

    fn clear_agent_attribution(&self, _agent_alias: &str) -> std::io::Result<usize> {
        Ok(0)
    }

    fn rename_agent_attribution(&self, _from: &str, _to: &str) -> std::io::Result<usize> {
        Ok(0)
    }

    fn count_agent_attribution(&self, _agent_alias: &str) -> std::io::Result<usize> {
        Ok(0)
    }

    fn session_exists(&self, session_key: &str) -> bool {
        self.get_session_metadata(session_key).is_some()
    }

    /// Set or update the human-readable name for a session.
    fn set_session_name(&self, _session_key: &str, _name: &str) -> std::io::Result<()> {
        Ok(())
    }

    /// Get the human-readable name for a session (if set).
    fn get_session_name(&self, _session_key: &str) -> std::io::Result<Option<String>> {
        Ok(None)
    }

    /// Whether [`Self::set_generated_session_title`] stores anything. A
    /// caller checks this before spending a model call on a title.
    fn stores_generated_titles(&self) -> bool {
        false
    }

    /// Identifies the session's current transcript: it changes only when the
    /// transcript is cleared, not when a turn appends to or rewrites it, so a
    /// caller can tell later that the conversation it read is gone. `None`
    /// for a missing session and for backends that don't track one.
    fn transcript_token(&self, _session_key: &str) -> Option<i64> {
        None
    }

    /// Record a generated topic title for an existing session that has
    /// neither a name nor a title yet, in one conditional write so a rename,
    /// delete or transcript reset that lands first wins. `transcript` is the
    /// [`Self::transcript_token`] read when the title was requested; a title
    /// written for another transcript is discarded. Returns whether the title
    /// was stored. Never creates a session row. Backends without title
    /// storage store nothing and return `Ok(false)`.
    fn set_generated_session_title(
        &self,
        _session_key: &str,
        _title: &str,
        _transcript: Option<i64>,
    ) -> std::io::Result<bool> {
        Ok(false)
    }

    /// Record the agent alias that owns a session.
    ///
    /// This is the unconditional setter. Persistent RPC Chat and gateway
    /// WebSocket admission do not call it: they go through
    /// `claim_session_agent_alias`, which records an owner only when none
    /// exists and refuses a session that another alias owns. The setter stays
    /// on the trait for trusted callers that must overwrite a recorded owner.
    ///
    /// # Compatibility note for custom backends
    ///
    /// The default implementation returns `Unsupported`. No admission path
    /// depends on this method, so a backend that leaves it unimplemented still
    /// admits sessions correctly as long as it implements
    /// `claim_session_agent_alias`; ownership is enforced by the claim, not by
    /// this setter.
    ///
    /// # Data model contract
    ///
    /// `agent_alias` is a string that identifies the owning agent. It
    /// corresponds to the key in `config.agents` (the `[agents.<alias>]`
    /// TOML section name). Admission records it once, on the claim that first
    /// attaches an owner; later changes go through
    /// `clear_agent_attribution` / `rename_agent_attribution`.
    ///
    /// # Migration path for existing backends
    ///
    /// Backends with session data from before these methods were introduced
    /// must backfill `agent_alias` metadata. That is what
    /// `adopt_session_agent_alias` (reached through
    /// `zeroclaw migrate session-ownership`) does; admission never adopts an
    /// ownerless history implicitly.
    fn set_session_agent_alias(
        &self,
        _session_key: &str,
        _agent_alias: &str,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session agent alias tracking not supported by this backend; cross-agent session isolation is unavailable",
        ))
    }

    /// Atomically claim ownership of a session for `agent_alias`.
    ///
    /// Unlike `set_session_agent_alias` (an idempotent setter that
    /// unconditionally overwrites), this is a compare-and-set: it records the
    /// alias only if the session has no owner, and reports a conflict if a
    /// *different* alias already owns it. Backends must perform the read and
    /// the conditional write under the same lock so two concurrent callers
    /// cannot both observe "no owner" and both write.
    ///
    /// Callers use this before loading history so a caller-controlled session
    /// key cannot reassign ownership and then expose another agent's
    /// transcript.
    ///
    /// # Return values
    /// - `Ok(ClaimOutcome::Claimed)` — no prior owner (now `agent_alias`) or
    ///   the session already belonged to `agent_alias`.
    /// - `Ok(ClaimOutcome::Conflict(existing))` — owned by a different alias.
    /// - `Ok(ClaimOutcome::NeedsMigration)` — no prior owner but the session
    ///   already carries transcript history. The handler MUST refuse to load
    ///   history; the only path allowed to attach ownership in this state is
    ///   the trusted migration CLI, via `adopt_session_agent_alias`.
    /// - `Err(Unsupported)` — backend does not track ownership. Persistent RPC
    ///   Chat and gateway WebSocket admission fail closed: empty and non-empty
    ///   sessions are both rejected, since an unowned identity cannot be safely
    ///   resumed.
    ///
    /// Returns `Err(Unsupported)` by default. Third-party backends that want
    /// cross-agent session isolation **must** override this method with a
    /// compare-and-set that reads and writes under one lock (SQLite does this
    /// with `INSERT … ON CONFLICT DO UPDATE … WHERE agent_alias IS NULL`). The
    /// trait default is not a usable implementation: the repository's JSONL
    /// session store does not override it, so admission over that backend
    /// refuses rather than claiming ownership it cannot enforce.
    ///
    /// Returning `Unsupported` tells the caller the backend cannot enforce
    /// ownership. Persistent RPC Chat and gateway WebSocket admission fail
    /// closed on such a backend: even an empty session is rejected, because
    /// resuming an unowned identity — persistent or request-scoped — would
    /// reintroduce the same cross-agent isolation gap the ownership model
    /// exists to close. The migration CLI refuses to enter the claim path on
    /// an unsupported backend entirely (see
    /// `cli-migrate-session-ownership-err-backend-unsupported`).
    fn claim_session_agent_alias(
        &self,
        _session_key: &str,
        _agent_alias: &str,
    ) -> std::io::Result<ClaimOutcome> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "claim_session_agent_alias not supported by this backend; \
             implement atomic compare-and-set for cross-agent session isolation",
        ))
    }

    /// Cheap capability probe for callers that need to know whether
    /// atomic ownership claim is supported *before* they decide to
    /// enter a code path that depends on it (e.g. the
    /// `migrate session-ownership` CLI refusing unsupported
    /// backends rather than silently degrading to a non-atomic
    /// read-then-overwrite fallback). Returns `true` when
    /// `claim_session_agent_alias` is implemented; the default
    /// reflects the trait's `Err(Unsupported)` default and returns
    /// `false`. Backends that override `claim_session_agent_alias`
    /// should override this as well.
    fn supports_atomic_claim(&self) -> bool {
        false
    }

    /// Atomically adopt an ownerless session for `agent_alias`, as the trusted
    /// migration CLI (`migrate session-ownership`) does for sessions that
    /// `claim_session_agent_alias` refused with `NeedsMigration`.
    ///
    /// Unlike `set_session_agent_alias` (which unconditionally overwrites any
    /// recorded owner), this is a compare-and-set *and* presence check:
    ///
    /// - `AdoptOutcome::Adopted` — the session had no owner and now belongs to
    ///   `agent_alias` (empty or non-empty alike), or already belonged to it.
    ///   The read + conditional write must be performed under one lock so two
    ///   concurrent adopters (or a claim racing an adoption) never both win.
    /// - `AdoptOutcome::Conflict(existing)` — the session is owned by a
    ///   different alias; adoption MUST NOT overwrite a concurrent owner.
    /// - `AdoptOutcome::Missing` — the session no longer exists (no metadata
    ///   row and no message rows); the CLI fails instead of inserting a ghost
    ///   row for a key that holds nothing.
    ///
    /// Returns `Err(Unsupported)` by default. Backends that override
    /// `claim_session_agent_alias` should override this as well.
    fn adopt_session_agent_alias(
        &self,
        _session_key: &str,
        _agent_alias: &str,
    ) -> std::io::Result<AdoptOutcome> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "adopt_session_agent_alias not supported by this backend; \
             implement atomic compare-and-set plus presence check",
        ))
    }

    /// Claim an inbound session without overwriting channel-only legacy
    /// ownership. Unsupported backends fail closed. An existing transcript
    /// with no attribution is not a new session: it is adopted only when the
    /// grant says so (see [`SessionClaimGrant::adopt_unattributed`]), and the
    /// backend decides that inside the same critical section as the write.
    ///
    /// Routing an inbound message to an agent is not permission to seize a
    /// transcript another agent already owns. Two distinct conversations can
    /// normalize onto one storage key, and an operator reassigning a channel
    /// from A to B makes the next inbound message collide with A's history.
    /// Backends MUST decide the claim and mutation in one storage critical
    /// section, so concurrent inbound turns cannot both observe an absent
    /// session and claim it independently.
    fn claim_session_with_authority(
        &self,
        _session_key: &str,
        _agent_alias: &str,
        _authority: &SessionClaimAuthority,
    ) -> std::io::Result<SessionOwnerClaim> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "session backend cannot atomically claim scoped ownership",
        ))
    }

    /// Get the agent alias associated with a session, if recorded.
    ///
    /// A read-only accessor for inspection and tooling. Ownership admission is
    /// decided by `claim_session_agent_alias`, not by this method; the
    /// migration CLI uses it to report recorded owners.
    ///
    /// # Compatibility note for custom backends
    ///
    /// The default implementation returns `Unsupported`. No admission path
    /// consults this method, so leaving it unimplemented does not change
    /// whether sessions are admitted; implement it when tooling must report
    /// the recorded owner.
    ///
    /// # Data model contract
    ///
    /// Returns `Ok(Some(alias))` if the session has a recorded owner,
    /// `Ok(None)` if the session exists but has no recorded owner, or
    /// `Err(Unsupported)` if the backend lacks ownership tracking.
    ///
    /// # Migration path for existing backends
    ///
    /// Backends with pre-existing session data must backfill `agent_alias`
    /// metadata through `adopt_session_agent_alias`; admission never adopts an
    /// ownerless history implicitly.
    fn get_session_agent_alias(&self, _session_key: &str) -> std::io::Result<Option<String>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session agent alias tracking not supported by this backend; cross-agent session isolation is unavailable",
        ))
    }

    /// Record whether this session's persisted transcript currently starts
    /// with the synthetic trim breadcrumb, as one canonical fact alongside
    /// the transcript itself. Callers must not infer this from message text
    /// on restore: a genuine first user turn that happens to equal the
    /// localized breadcrumb string must keep its turn-boundary role, and a
    /// crumb written under another locale must stay classified as synthetic.
    /// No-op for backends that don't track it (the caller falls back to
    /// treating the session as having no breadcrumb).
    fn set_session_trim_breadcrumb(
        &self,
        _session_key: &str,
        _present: bool,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Get the recorded breadcrumb provenance for a session. `None` means
    /// the backend doesn't track it or no session-level state exists yet
    /// (callers should assume `false`, not attempt text inference).
    fn get_session_trim_breadcrumb(&self, _session_key: &str) -> std::io::Result<Option<bool>> {
        Ok(None)
    }

    /// Replace a session's durable transcript and its breadcrumb provenance
    /// with the agent's authoritative post-turn state. Callers that own a
    /// trimmed in-memory history must use this instead of appending only the
    /// turn's delta. The default implementation performs two separate writes
    /// (`rewrite_messages` then `set_session_trim_breadcrumb`); they are
    /// serialized under the caller's lock (channel per-sender lock or the
    /// store's mutation guard) so concurrent turns cannot interleave, but the
    /// pair is not crash-atomic. A crash between the two writes can leave
    /// transcript and flag temporarily out of sync, recoverable on the next
    /// trim. Both built-in backends override this with a stronger guarantee:
    /// `SqliteSessionBackend` makes the pair atomic inside one transaction,
    /// and the JSONL `SessionStore` rolls the transcript back to its
    /// pre-replace content when the breadcrumb write fails, so an in-process
    /// failure converges back to the last known-good pair instead of leaving
    /// a new transcript paired with a stale flag (a process crash between the
    /// two file writes can still split them, since JSONL uses two files).
    /// Backends that can provide a transaction should follow SQLite's
    /// example; ones limited to independent writes should follow JSONL's.
    fn replace_conversation_state(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<()> {
        self.rewrite_messages(session_key, messages)?;
        self.set_session_trim_breadcrumb(session_key, breadcrumb_present)
    }

    /// Replace the durable transcript and breadcrumb flag only if the session
    /// still exists. Returns `Ok(true)` when the replacement was written and
    /// `Ok(false)` when the session was already deleted, in which case
    /// nothing is written and, in particular, no fresh session row or file is
    /// recreated for the deleted key.
    ///
    /// Post-turn persistence must use this instead of
    /// [`replace_conversation_state`](Self::replace_conversation_state):
    /// a bare existence check followed by a separate replace is a
    /// check-then-act race — a `DELETE /api/sessions/{id}` (or any other
    /// deleter) committing between the two recreates durable state the user
    /// just wiped, since both the SQLite breadcrumb upsert and the JSONL
    /// rewrite recreate their rows/files unconditionally.
    ///
    /// The default implementation is check-then-act and therefore only
    /// best-effort. Backends with a serializing primitive close the race by
    /// overriding it: `SqliteSessionBackend` performs the existence check and
    /// both writes inside one transaction under the connection mutex (which
    /// the deleter also holds), and the JSONL `SessionStore` holds its
    /// mutation guard across the existence probe and both file writes (which
    /// its deleter also holds).
    fn replace_conversation_state_if_exists(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<bool> {
        if !self.session_exists(session_key) {
            return Ok(false);
        }
        self.replace_conversation_state(session_key, messages, breadcrumb_present)?;
        Ok(true)
    }

    /// Append one message only if the session still exists, with the same
    /// contract as
    /// [`replace_conversation_state_if_exists`](Self::replace_conversation_state_if_exists):
    /// `Ok(false)` means the session was already gone and nothing was
    /// written, so no transcript, row or sidecar is recreated for the key.
    /// For a writer that holds no claim on the session, such as startup
    /// restoration closing a turn it read earlier, where cleanup removing
    /// the session in between must win.
    ///
    /// The default implementation is check-then-act and only best-effort.
    /// Both built-in backends override it with the same atomic probe and
    /// write that their `replace_conversation_state_if_exists` uses.
    fn append_if_exists(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        if !self.session_exists(session_key) {
            return Ok(false);
        }
        self.append(session_key, message)?;
        Ok(true)
    }

    /// Record the trim breadcrumb flag only if the session still exists, with
    /// the same contract as [`append_if_exists`](Self::append_if_exists).
    /// Unlike a replacement, it leaves the transcript as it stands, so a
    /// message appended after the caller read the transcript survives.
    ///
    /// The default implementation is check-then-act and only best-effort.
    /// Both built-in backends override it atomically.
    fn set_session_trim_breadcrumb_if_exists(
        &self,
        session_key: &str,
        present: bool,
    ) -> std::io::Result<bool> {
        if !self.session_exists(session_key) {
            return Ok(false);
        }
        self.set_session_trim_breadcrumb(session_key, present)?;
        Ok(true)
    }

    /// Delete the recorded owner of `session_key` if it is still owned by
    /// `agent_alias`, still empty, and carries no transcript — rolls back an
    /// owner-only ghost row left when a caller claims a session but then fails
    /// to install the live one. Returns whether a row was removed. Defaults to
    /// `Ok(false)`; only claim-capable backends need to implement it.
    fn unclaim_if_ownerless_and_empty(
        &self,
        _session_key: &str,
        _agent_alias: &str,
    ) -> std::io::Result<bool> {
        Ok(false)
    }

    fn set_session_context(
        &self,
        _session_key: &str,
        _context: SessionContext<'_>,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn get_session_metadata(&self, session_key: &str) -> Option<SessionMetadata> {
        let messages = self.load(session_key);
        if messages.is_empty() {
            return None;
        }
        Some(SessionMetadata {
            key: session_key.to_string(),
            name: self.get_session_name(session_key).ok().flatten(),
            title: None,
            created_at: Utc::now(),
            last_activity: Utc::now(),
            message_count: messages.len(),
            agent_alias: None,
            channel_id: None,
            room_id: None,
            sender_id: None,
            principal_id: None,
        })
    }

    /// Record the authenticated principal that owns a session (RFC 7141).
    /// Called at `session/new` when the dispatcher has a real (non-sentinel)
    /// principal bound. No-op for backends without the column.
    fn set_session_principal(
        &self,
        _session_key: &str,
        _principal_id: &str,
    ) -> std::io::Result<()> {
        // Fail closed: a backend that cannot record the owner cannot isolate
        // the session after a restart. Callers that need isolation treat this
        // as a failed creation rather than a silently ownerless row.
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this session backend does not record an owning principal",
        ))
    }

    /// Invoke a disclosure effect under the backend's owner-read boundary.
    fn with_session_owner(
        &self,
        _session_key: &str,
        _effect: &mut dyn FnMut(Option<&str>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "guarded session disclosure unsupported",
        ))
    }

    /// Authorize after the backend serialization boundary, retaining the guard
    /// through the exact-owner mutation. Unsupported stores fail closed.
    fn delete_session_authorized(
        &self,
        _session_key: &str,
        _expected_owner: Option<&str>,
        _authorize: &SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "guarded session deletion unsupported",
        ))
    }

    /// Backends with no state effect still admit against the caller's locked
    /// live incarnation. Persisting implementations must resolve the stored owner
    /// under their mutation lock instead of trusting this fallback identity.
    fn set_session_state_authorized(
        &self,
        _session_key: &str,
        _state: &str,
        _turn_id: Option<&str>,
        live_owner: Option<&str>,
        authorize: &SessionEffectAuthorization<'_>,
    ) -> std::io::Result<()> {
        let _authority = authorize(live_owner)?;
        Ok(())
    }

    /// Delete only a matching stored owner. Backends without ownership support
    /// fail closed without deleting anything.
    fn delete_session_owned(
        &self,
        _session_key: &str,
        _owner_principal_id: &str,
    ) -> std::io::Result<bool> {
        Ok(false)
    }

    /// Delete a logical session's complete key set only when every existing
    /// key belongs to `owner_principal_id`. Transactional backends must
    /// override this so an ownership mismatch or a later failure cannot
    /// remove only part of the session and its owned metadata. Backends
    /// without owner-predicated key-set deletion fail closed.
    fn delete_session_key_set_owned(
        &self,
        _session_keys: &[&str],
        _owner_principal_id: &str,
    ) -> std::io::Result<bool> {
        Ok(false)
    }

    /// Set the session state (e.g. "idle", "running", "error").
    /// `turn_id` identifies the current turn (set when running, cleared on idle).
    fn set_session_state(
        &self,
        _session_key: &str,
        _state: &str,
        _turn_id: Option<&str>,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Persist a turn's session state, logging failures and retrying a
    /// terminal state (`idle`, `error`) once.
    ///
    /// The terminal write is the only thing that clears a `running` row. When
    /// it is lost — a SQLite connection that stays busy past its timeout, for
    /// example — nothing retries it, nothing logs it, and every client that
    /// reads the state keeps treating the session as busy until the next
    /// start recovers the row. So the failure is logged instead of being
    /// discarded, and a terminal state gets one more attempt.
    fn record_session_state(
        &self,
        session_key: &str,
        state: &str,
        turn_id: Option<&str>,
    ) -> std::io::Result<()> {
        let terminal = matches!(state, "idle" | "error");
        match self.set_session_state(session_key, state, turn_id) {
            Ok(()) => Ok(()),
            Err(first) => {
                log_session_state_failure(session_key, state, &first, terminal);
                if !terminal {
                    return Err(first);
                }
                self.set_session_state(session_key, state, turn_id)
            }
        }
    }

    /// Clear a stored `running` row to `idle` only while it still belongs to the
    /// observed turn.
    ///
    /// A turn writes its own id when it starts, so a row whose id no longer
    /// matches the observed one belongs to a newer turn and must keep its
    /// state. Matching on the turn identity — rather than writing `idle`
    /// unconditionally — is what keeps a Stop request from closing a turn that
    /// was admitted after the stale check. Implementations that cannot express
    /// the condition fail closed rather than clearing an unverified row.
    ///
    /// Returns [`StaleSettlement::Settled`] when the observed row was cleared,
    /// [`StaleSettlement::Superseded`] when it already belongs to another turn,
    /// and [`StaleSettlement::Unsupported`] for backends that cannot express
    /// the condition. A caller must not report a successful abort for anything
    /// but `Settled`.
    fn settle_stale_session_state(
        &self,
        _session_key: &str,
        _observed_turn_id: Option<&str>,
    ) -> std::io::Result<StaleSettlement> {
        Ok(StaleSettlement::Unsupported)
    }

    /// Get the current session state. Returns `None` if the backend doesn't track state.
    fn get_session_state(&self, _session_key: &str) -> std::io::Result<Option<SessionState>> {
        Ok(None)
    }

    /// List sessions currently in "running" state.
    fn list_running_sessions(&self) -> Vec<SessionMetadata> {
        Vec::new()
    }

    /// List sessions stuck in "running" state longer than `threshold_secs`.
    fn list_stuck_sessions(&self, _threshold_secs: u64) -> Vec<SessionMetadata> {
        Vec::new()
    }
}

/// Report a failed session-state write. A lost terminal write leaves the row
/// at `running`, so the state and whether a retry follows belong in the log.
fn log_session_state_failure(session_key: &str, state: &str, error: &std::io::Error, retry: bool) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "session_key": session_key,
                "state": state,
                "retry": retry,
                "error": error.to_string(),
            })),
        "session state write failed"
    );
}

/// Session state information.
#[derive(Debug, Clone)]
pub struct SessionState {
    /// Current state: "idle", "running", or "error".
    pub state: String,
    /// Turn ID of the active or last turn.
    pub turn_id: Option<String>,
    /// When the current state was entered.
    pub turn_started_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default exchange append is best effort: when a message fails
    /// after earlier ones were written, those are taken back, so the store
    /// ends as it started.
    #[test]
    fn default_append_exchange_takes_back_what_a_failure_leaves_behind() {
        struct SecondAppendFails {
            messages: std::sync::Mutex<Vec<ChatMessage>>,
        }
        impl SessionBackend for SecondAppendFails {
            fn load(&self, _key: &str) -> Vec<ChatMessage> {
                self.messages.lock().unwrap().clone()
            }
            fn append(&self, _key: &str, message: &ChatMessage) -> std::io::Result<()> {
                let mut messages = self.messages.lock().unwrap();
                if messages.len() == 1 {
                    return Err(std::io::Error::other("simulated write failure"));
                }
                messages.push(message.clone());
                Ok(())
            }
            fn remove_last(&self, _key: &str) -> std::io::Result<bool> {
                Ok(self.messages.lock().unwrap().pop().is_some())
            }
            fn list_sessions(&self) -> Vec<String> {
                Vec::new()
            }
        }

        let backend = SecondAppendFails {
            messages: std::sync::Mutex::new(Vec::new()),
        };
        let result = backend.append_exchange(
            "s1",
            &[ChatMessage::user("first"), ChatMessage::assistant("second")],
        );
        assert!(result.is_err());
        assert!(backend.load("s1").is_empty());
    }

    #[test]
    fn session_metadata_is_constructible() {
        let meta = SessionMetadata {
            key: "test".into(),
            name: None,
            title: None,
            created_at: Utc::now(),
            last_activity: Utc::now(),
            message_count: 5,
            agent_alias: None,
            channel_id: None,
            room_id: None,
            sender_id: None,
            principal_id: None,
        };
        assert_eq!(meta.key, "test");
        assert_eq!(meta.message_count, 5);
    }

    #[test]
    fn session_query_defaults() {
        let q = SessionQuery::default();
        assert!(q.keyword.is_none());
        assert!(q.limit.is_none());
    }

    #[test]
    fn claim_decision_adopts_unattributed_only_with_the_grant() {
        let mut grant = SessionClaimGrant::default();
        // An absent session is always creatable.
        assert_eq!(decide_session_claim(None, "solo", &grant), Ok(()));

        // An existing transcript with no attribution predates ownership
        // stamping: refused by default, adopted only with the grant.
        let legacy = Some((None, None));
        assert_eq!(
            decide_session_claim(legacy, "solo", &grant),
            Err(SessionOwnershipDenial::Unattributed)
        );
        grant.adopt_unattributed = true;
        assert_eq!(decide_session_claim(legacy, "solo", &grant), Ok(()));

        // The adoption bit never widens an explicit agent or a channel the
        // caller does not own.
        assert_eq!(
            decide_session_claim(Some((Some("other"), None)), "solo", &grant),
            Err(SessionOwnershipDenial::ForeignAgent("other".into()))
        );
        assert_eq!(
            decide_session_claim(Some((None, Some("discord.ops"))), "solo", &grant),
            Err(SessionOwnershipDenial::ForeignChannel("discord.ops".into()))
        );
        grant.channels.insert("discord.ops".into());
        assert_eq!(
            decide_session_claim(Some((None, Some("discord.ops"))), "solo", &grant),
            Ok(())
        );
        assert_eq!(
            decide_session_claim(
                Some((Some("solo"), Some("discord.ops"))),
                "solo",
                &SessionClaimGrant::default()
            ),
            Ok(())
        );
    }

    /// The default `claim_session_agent_alias` implementation returns
    /// `Err(Unsupported)` so handlers can detect backends that do not
    /// implement atomic ownership tracking.
    #[test]
    fn default_claim_returns_unsupported() {
        struct MinimalBackend;
        impl SessionBackend for MinimalBackend {
            fn load(&self, _session_key: &str) -> Vec<ChatMessage> {
                Vec::new()
            }
            fn append(&self, _session_key: &str, _message: &ChatMessage) -> std::io::Result<()> {
                Ok(())
            }
            fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
                Ok(false)
            }
            fn list_sessions(&self) -> Vec<String> {
                Vec::new()
            }
        }

        let result = MinimalBackend.claim_session_agent_alias("test", "alice");
        let err = result.expect_err("default claim_session_agent_alias must return Err");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::Unsupported,
            "error kind must be Unsupported"
        );
        assert!(
            err.to_string().contains("not supported"),
            "error message must contain 'not supported': {}",
            err
        );
    }

    #[test]
    fn session_prompt_budget_counts_the_attachment_separator() {
        let budget = SessionPromptBudget::new(10, 16);
        assert!(budget.permits("tail"));
        assert!(
            !budget.permits("tail!"),
            "the two newlines separating a non-empty attachment tail must count"
        );
    }

    #[test]
    fn unlimited_session_prompt_budget_permits_any_rendered_tail() {
        assert!(SessionPromptBudget::new(usize::MAX, 0).permits("tail"));
    }

    #[test]
    fn session_prompt_budget_uses_characters_not_bytes() {
        let budget = SessionPromptBudget::new("Зберегти".chars().count(), 13);
        assert!(budget.permits("继续"));
    }

    /// A backend whose state writes fail a fixed number of times before one
    /// succeeds, so the retry path can be observed without a real SQLite file.
    struct FlakyStateBackend {
        failures_left: std::sync::Mutex<usize>,
        writes: std::sync::Mutex<Vec<(String, Option<String>)>>,
    }

    impl FlakyStateBackend {
        fn new(failures: usize) -> Self {
            Self {
                failures_left: std::sync::Mutex::new(failures),
                writes: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn write_count(&self) -> usize {
            self.writes.lock().unwrap().len()
        }
    }

    impl SessionBackend for FlakyStateBackend {
        fn load(&self, _session_key: &str) -> Vec<ChatMessage> {
            Vec::new()
        }
        fn append(&self, _session_key: &str, _message: &ChatMessage) -> std::io::Result<()> {
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn set_session_state(
            &self,
            session_key: &str,
            state: &str,
            turn_id: Option<&str>,
        ) -> std::io::Result<()> {
            self.writes
                .lock()
                .unwrap()
                .push((state.to_string(), turn_id.map(str::to_owned)));
            let mut failures = self.failures_left.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(std::io::Error::other(format!(
                    "busy writing {state} for {session_key}"
                )));
            }
            Ok(())
        }
    }

    #[test]
    fn terminal_state_write_is_retried_once_after_a_failure() {
        let backend = FlakyStateBackend::new(1);
        backend
            .record_session_state("gw_retry", "idle", None)
            .expect("the retry succeeds");
        assert_eq!(
            backend.write_count(),
            2,
            "one failed attempt plus one retry"
        );
    }

    #[test]
    fn terminal_state_write_gives_up_after_the_retry() {
        let backend = FlakyStateBackend::new(2);
        assert!(
            backend
                .record_session_state("gw_stuck", "error", Some("turn-1"))
                .is_err(),
            "a terminal write that fails twice must not report success"
        );
        assert_eq!(backend.write_count(), 2, "exactly one retry, not a loop");
    }

    #[test]
    fn running_state_write_is_not_retried() {
        let backend = FlakyStateBackend::new(1);
        assert!(
            backend
                .record_session_state("gw_start", "running", Some("turn-2"))
                .is_err(),
            "a lost running write leaves no stale row to recover"
        );
        assert_eq!(backend.write_count(), 1, "the start path is not retried");
    }
}

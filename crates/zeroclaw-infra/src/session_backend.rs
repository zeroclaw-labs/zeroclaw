//! Trait abstraction for session persistence backends.

use chrono::{DateTime, Utc};
use zeroclaw_api::model_provider::ChatMessage;

use crate::session_disposition::{
    SessionDispositionIdentity, SessionDispositionObservation, SessionDispositionWitness,
};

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

/// A persisted chat row. The optional opaque ID identifies this assistant
/// reply to a reconnecting native client; it is not part of the model message.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionTranscriptRow {
    #[serde(flatten)]
    pub message: ChatMessage,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_reply_occurrence"
    )]
    pub reply_occurrence: Option<String>,
}

impl SessionTranscriptRow {
    pub(crate) fn from_json_line(line: &str) -> serde_json::Result<Self> {
        // Older readers recognized the message independently of extension
        // fields. An ambiguous (e.g. duplicate) marker or legacy positional
        // encoding provides no identity, but cannot erase a valid message.
        serde_json::from_str(line).or_else(|error| {
            serde_json::from_str::<ChatMessage>(line)
                .map(Into::into)
                .map_err(|_| error)
        })
    }
}

impl From<ChatMessage> for SessionTranscriptRow {
    fn from(message: ChatMessage) -> Self {
        Self {
            message,
            reply_occurrence: None,
        }
    }
}

fn read_reply_occurrence<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    // An unrecognized marker is not proof of identity, but neither should it
    // make an otherwise valid message disappear during compaction.
    Ok(
        match <serde_json::Value as serde::Deserialize>::deserialize(deserializer)? {
            serde_json::Value::String(id) if !id.is_empty() => Some(id),
            _ => None,
        },
    )
}

/// A caller-owned, synchronous authority hold. Storage knows no runtime policy.
pub trait SessionEffectGuard {}
impl<T> SessionEffectGuard for T {}

pub type SessionEffectAuthorization<'a> =
    dyn Fn(Option<&str>) -> std::io::Result<Box<dyn SessionEffectGuard + 'a>> + 'a;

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

    /// Like `load`, including any native reply identity actually persisted.
    /// A backend without identity support supplies ordinary, unmarked rows.
    fn load_transcript_rows(&self, session_key: &str) -> Vec<SessionTranscriptRow> {
        self.load(session_key).into_iter().map(Into::into).collect()
    }

    /// Strict counterpart for seeding live history without hiding a read error.
    fn try_load_transcript_rows(
        &self,
        session_key: &str,
    ) -> std::io::Result<Vec<SessionTranscriptRow>> {
        Ok(self
            .try_load(session_key)?
            .into_iter()
            .map(Into::into)
            .collect())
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

    /// Append the row and its presentation metadata together. Legacy stores
    /// still persist the reply; their later reads cannot establish its identity.
    fn append_transcript_row(
        &self,
        session_key: &str,
        row: &SessionTranscriptRow,
    ) -> std::io::Result<()> {
        self.append(session_key, &row.message)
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

    /// Record the agent alias that owns a session. Called on WebSocket
    /// handshake when the alias is known. No-op for backends that don't
    /// track per-agent attribution.
    fn set_session_agent_alias(
        &self,
        _session_key: &str,
        _agent_alias: &str,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Get the agent alias associated with a session, if recorded.
    fn get_session_agent_alias(&self, _session_key: &str) -> std::io::Result<Option<String>> {
        Ok(None)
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

    /// Preserve the caller's exact surviving row identities and breadcrumb
    /// under the ordinary delete-versus-replace boundary.
    fn replace_transcript_rows_if_exists(
        &self,
        session_key: &str,
        rows: &[SessionTranscriptRow],
        breadcrumb_present: bool,
    ) -> std::io::Result<bool> {
        let messages: Vec<_> = rows.iter().map(|row| row.message.clone()).collect();
        self.replace_conversation_state_if_exists(session_key, &messages, breadcrumb_present)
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

    /// Return the identity of a backend participating in witnessed Goal-bound
    /// deletion. Unsupported stores retain ordinary non-Goal behavior.
    fn session_disposition_identity(&self) -> std::io::Result<SessionDispositionIdentity> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "witnessed session deletion unsupported",
        ))
    }

    /// Perform the existing authorized deletion and emit its witness at the
    /// same commit point. An absent session must not produce a receipt.
    fn delete_session_with_disposition(
        &self,
        _witness: &SessionDispositionWitness,
        _expected_owner: Option<&str>,
        _authorize: &SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "witnessed session deletion unsupported",
        ))
    }

    /// Inspect the exact operation without retrying the session effect.
    fn observe_session_disposition(
        &self,
        _witness: &SessionDispositionWitness,
    ) -> std::io::Result<SessionDispositionObservation> {
        Ok(SessionDispositionObservation::Indeterminate)
    }

    /// Acknowledge only this operation after the canonical task store records
    /// that it committed. A retry must not touch a reused session.
    fn acknowledge_session_disposition(
        &self,
        _witness: &SessionDispositionWitness,
    ) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "witnessed session deletion unsupported",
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

    fn assert_native_row_lifecycle(kind: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let open = || crate::make_session_backend(tmp.path(), kind).unwrap();
        let key = "equal-replies";
        let reply = |id: &str| SessionTranscriptRow {
            message: ChatMessage::assistant("same"),
            reply_occurrence: Some(id.to_owned()),
        };
        let backend = open();
        let original = [reply("first"), reply("second")];
        assert!(
            !backend
                .replace_transcript_rows_if_exists(key, &original, true)
                .unwrap()
        );
        for row in &original {
            backend.append_transcript_row(key, row).unwrap();
        }
        backend
            .append(key, &ChatMessage::assistant("same"))
            .unwrap();
        let mut rows = backend.try_load_transcript_rows(key).unwrap();
        rows.push(reply("third"));
        assert!(
            backend
                .replace_transcript_rows_if_exists(key, &rows, false)
                .unwrap()
        );
        drop(backend);

        let backend = open();
        let mut retained = backend.try_load_transcript_rows(key).unwrap();
        let ids = |rows: &[SessionTranscriptRow]| {
            rows.iter()
                .map(|r| r.reply_occurrence.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&retained),
            [
                Some("first".into()),
                Some("second".into()),
                None,
                Some("third".into())
            ]
        );
        retained.remove(0);
        assert!(
            backend
                .replace_transcript_rows_if_exists(key, &retained, true)
                .unwrap()
        );
        drop(backend);

        let backend = open();
        assert_eq!(
            ids(&backend.load_transcript_rows(key)),
            [Some("second".into()), None, Some("third".into())]
        );
        assert_eq!(
            backend.get_session_trim_breadcrumb(key).unwrap(),
            Some(true)
        );
        let plain = serde_json::json!({"role":"assistant","content":"same"});
        assert_eq!(
            serde_json::to_value(backend.try_load(key).unwrap()).unwrap(),
            serde_json::json!([plain, plain, plain])
        );
        assert!(
            backend
                .update_last(key, &ChatMessage::assistant("same"))
                .unwrap()
        );
        assert_eq!(
            ids(&backend.try_load_transcript_rows(key).unwrap()),
            [Some("second".into()), None, None]
        );
        assert!(backend.delete_session(key).unwrap());
        assert!(
            !backend
                .replace_transcript_rows_if_exists(key, &retained, true)
                .unwrap()
        );
        assert!(!backend.session_exists(key));
        assert_eq!(backend.get_session_trim_breadcrumb(key).unwrap(), None);
    }

    #[test]
    fn sqlite_native_rows_survive_only_their_own_rewrites() {
        assert_native_row_lifecycle("sqlite");
    }

    #[test]
    fn jsonl_native_rows_survive_only_their_own_rewrites() {
        assert_native_row_lifecycle("jsonl");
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

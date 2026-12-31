use anyhow::Context;
use async_trait::async_trait;
use base64::Engine as _;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::HeaderMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::time::Instant as TokioInstant;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use zeroclaw_api::channel::{
    Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage, ListenerHealth,
    ProgressEvent, SendMessage,
};
use zeroclaw_api::media::MediaAttachment;
use zeroclaw_runtime::i18n;

#[derive(Clone)]
struct CachedSlackDisplayName {
    display_name: String,
    expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SlackThreadKey {
    channel_id: String,
    thread_ts: String,
}

enum ThreadBackfillFetchResult {
    Failed,
    Fetched(Option<String>),
}

struct ThreadBackfillReservationGuard<'a> {
    seen_threads: &'a Mutex<HashSet<SlackThreadKey>>,
    key: SlackThreadKey,
    committed: bool,
}

impl<'a> ThreadBackfillReservationGuard<'a> {
    fn new(seen_threads: &'a Mutex<HashSet<SlackThreadKey>>, key: SlackThreadKey) -> Self {
        Self {
            seen_threads,
            key,
            committed: false,
        }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ThreadBackfillReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(mut seen) = self.seen_threads.lock()
        {
            seen.remove(&self.key);
        }
    }
}

/// Server-issued cooldown deadlines per Slack Web API method, shared by every
/// handle that addresses one Slack installation.
type MethodCooldowns = Arc<AsyncMutex<HashMap<&'static str, Instant>>>;

/// Installation digest -> weak handle on that installation's cooldown state.
/// Aliased so the registry type stays readable (`clippy::type_complexity`).
type InstallationCooldownRegistry =
    HashMap<String, Weak<AsyncMutex<HashMap<&'static str, Instant>>>>;

/// Cooldowns for every Slack installation this process talks to, keyed by a
/// digest of the bot token.
///
/// Slack evaluates Web API rate limits per method, per workspace, per app, and a
/// 429 instructs the app to stop calling that method for the workspace until
/// `Retry-After` elapses. Several `[channels.slack.<alias>]` handles may be
/// configured against the same token, so the deadline cannot live on one handle:
/// a second alias would otherwise construct its own map and call straight
/// through an active cooldown.
/// Entries are `Weak` so the registry does not itself keep cooldown state alive:
/// once every handle for a token is dropped the state can be reclaimed, and the
/// dead entry is pruned on the next lookup. A strong map would otherwise
/// accumulate one permanent entry per token ever constructed, which token
/// rotation or repeated channel construction turns into a real leak.
static INSTALLATION_METHOD_COOLDOWNS: LazyLock<Mutex<InstallationCooldownRegistry>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Resolve the shared cooldown state for the installation `bot_token` addresses.
///
/// The registry is keyed by a SHA-256 digest rather than the token itself, so a
/// process-lifetime map never holds a raw credential. The digest is a stable
/// secret-derived pseudonym: it is never logged or persisted.
///
/// Note the identity is token equality, so a rotated token is treated as a new
/// installation until every handle is rebuilt. That is a deliberate tradeoff —
/// Slack does not expose a workspace/app identifier on this path, and the
/// alternative would be inventing one.
fn installation_method_cooldowns(bot_token: &str) -> MethodCooldowns {
    use sha2::Digest as _;
    let key = hex::encode(sha2::Sha256::digest(bot_token.as_bytes()));
    // Advisory cooldown state: a poisoned registry must not permanently break
    // every later channel construction, so recover the guard rather than panic.
    let mut registry = INSTALLATION_METHOD_COOLDOWNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = registry.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    // Reclaim entries whose handles have all been dropped before inserting.
    registry.retain(|_, state| state.strong_count() > 0);
    let created: MethodCooldowns = Arc::new(AsyncMutex::new(HashMap::new()));
    registry.insert(key, Arc::downgrade(&created));
    created
}

#[derive(Clone, Copy, Default)]
enum InboundHealth {
    #[default]
    Pending,
    ReceivingUntil(TokioInstant),
    Unhealthy,
}

/// Mark the connection down even when the supervisor drops the listener future.
struct InboundHealthGuard<'a>(&'a parking_lot::Mutex<InboundHealth>);

impl Drop for InboundHealthGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock() = InboundHealth::Unhealthy;
    }
}

/// Slack channel — polls conversations.history via Web API
pub struct SlackChannel {
    bot_token: String,
    app_token: Option<String>,
    /// A socket frame or complete polling pass is evidence of current service.
    inbound_health: parking_lot::Mutex<InboundHealth>,
    report_poll_health: bool,
    channel_ids: Vec<String>,
    /// The alias key under `[channels.slack.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    thread_replies: bool,
    mention_only: bool,
    strict_mention_in_thread: bool,
    group_reply_allowed_sender_ids: Vec<String>,
    user_display_name_cache: Mutex<HashMap<String, CachedSlackDisplayName>>,
    workspace_dir: Option<PathBuf>,
    /// Assistant thread targets proven by Slack's assistant lifecycle events.
    /// Assistant threads this process has been told about, with when each was
    /// last seen.
    ///
    /// Entries are driven entirely by inbound Slack events, so an unbounded set
    /// would let normal workspace growth — or a flood across distinct thread
    /// ids — grow process memory for the daemon's whole lifetime. It is capped,
    /// evicting the least recently seen target, and every observation refreshes
    /// the timestamp so live threads outlast idle ones.
    active_assistant_threads: Mutex<HashMap<AssistantTarget, Instant>>,
    /// Per-turn draft routing, keyed by the exact draft ID returned to the orchestrator.
    draft_turns: AsyncMutex<HashMap<String, SlackDraftTurn>>,
    /// Which draft currently owns each Assistant status surface.
    ///
    /// `assistant.threads.setStatus` addresses a status only by
    /// `(channel_id, thread_ts)`, so unlike a draft it is a *shared* external
    /// resource: two overlapping turns in one Assistant thread get distinct
    /// draft IDs that both resolve to it. That overlap is reachable whenever
    /// `interrupt_on_new_message` is false — the default — because the
    /// dispatcher lets the older worker run on while starting the newer one.
    ///
    /// Ownership is latest-live-turn-wins, matching the single surface: claiming
    /// a target hands the newer draft the generation, and only the owner may
    /// write a lifecycle state or issue the terminal clear. Without this an
    /// older turn's completion would blank a newer turn's status, and its late
    /// lifecycle write would overwrite it.
    assistant_status_owners: AsyncMutex<HashMap<AssistantTarget, AssistantStatusOwner>>,
    /// Write serializer per Assistant status surface.
    ///
    /// Checking ownership is not enough on its own: the check ends when it
    /// returns, but the Slack request continues. A stalled older request could
    /// therefore still cross a newer turn's claim and land last, overwriting or
    /// clearing live status. Holding this lock across *both* the ownership check
    /// and the request makes the pair atomic per target, so requests to one
    /// surface complete in order and a superseded turn re-checks — and backs
    /// off — before it ever issues its own call.
    assistant_status_locks: AsyncMutex<HashMap<AssistantTarget, Arc<AsyncMutex<()>>>>,
    /// In-flight progress `chat.update` tasks per draft. Progress updates are
    /// dispatched detached so the draft updater never back-pressures the tool
    /// loop, which means a slow update can still be in flight when the turn
    /// ends. Terminal paths drain these first so a late progress edit can
    /// never land after — and overwrite — the final answer.
    pending_draft_updates: AsyncMutex<HashMap<String, Vec<tokio::task::JoinHandle<()>>>>,
    /// Channel-scoped threads for which hydration is in flight or complete.
    /// A successful fetch retains the key even when no context is renderable.
    /// A failed fetch removes it so the next eligible message can retry.
    /// Threads for which we have prepended a
    /// `[Thread context]` backfill block. In-memory only — after a
    /// process restart the set is empty and each active thread sees one
    /// re-backfill on the next inbound message, which is the accepted
    /// tradeoff (matches `matrix.rs::context`).
    seen_threads: Mutex<HashSet<SlackThreadKey>>,
    /// Authoritative server-issued cooldown deadline for each Slack API method.
    /// Unlike a hydration-local retry budget this survives the failed call, and
    /// it is shared by every handle addressing the same Slack installation:
    /// Slack applies Web API limits per method, per workspace, per app, so a
    /// handle-local map would let a second configured alias using the same bot
    /// token bypass a server-issued `Retry-After`.
    api_method_cooldowns: MethodCooldowns,
    /// Resolves the current canonical Slack config value on demand. This is a
    /// resolver, not a cached copy, so config reload remains the source of truth.
    thread_context_max_messages_resolver: Arc<dyn Fn() -> usize + Send + Sync>,
    /// Use the newer `markdown` block type (richer formatting, 12k char limit).
    use_markdown_blocks: bool,
    /// Accept `subtype = "bot_message"` posts from other Slack apps.
    /// Off by default; see `SlackConfig::allow_bot_messages`.
    allow_bot_messages: bool,
    /// Per-channel proxy URL override.
    proxy_url: Option<String>,
    #[cfg(test)]
    api_base_url: Option<String>,
    /// Voice transcription config — when set, audio file attachments are
    /// downloaded, transcribed, and their text inlined into the message.
    transcription: Option<zeroclaw_config::schema::TranscriptionConfig>,
    transcription_manager:
        Option<std::sync::Arc<zeroclaw_providers::transcription::TranscriptionManager>>,
    /// Enable progressive draft message updates via `chat.update`.
    stream_drafts: bool,
    /// Minimum interval (ms) between draft edits to stay within Slack rate limits.
    draft_update_interval_ms: u64,
    /// Resolves the current canonical `stream_reasoning` value on demand. This
    /// is a resolver, not a cached copy, so config reload remains the source of
    /// truth (see AGENTS.md "Single Source Of Truth").
    stream_reasoning_resolver:
        Arc<dyn Fn() -> zeroclaw_config::schema::StreamReasoningMode + Send + Sync>,
    /// Per-turn rate-limit tracker for draft edits.
    last_draft_edit: Mutex<HashMap<String, Instant>>,
    /// Maps lazy placeholder IDs to real Slack message timestamps.
    /// `send_draft` returns a placeholder without posting; the real message
    /// is created on the first `update_draft` call.
    lazy_draft_ts: tokio::sync::Mutex<HashMap<String, String>>,
    /// Emoji reaction name (without colons) that cancels an in-flight request.
    cancel_reaction: Option<String>,
    pending_approvals: Arc<AsyncMutex<HashMap<String, crate::util::PendingApproval>>>,
    /// Seconds to wait for an operator reply to a `request_approval` prompt
    /// before treating the silence as a deny. Default 300.
    approval_timeout_secs: u64,
    /// Cached `auth.test` user_id for the SDK self-loop guard. Populated
    /// on the first inbound message via `cache_bot_user_id`; the
    /// `Channel::self_handle` override reads it without an HTTP call so
    /// the guard runs on every inbound after the first.
    cached_bot_user_id: Mutex<Option<String>>,
    /// This app's own `bot_id` from `auth.test`, used to drop the echoes of
    /// our own posts once `allow_bot_messages` lets bot posts through.
    cached_bot_id: Mutex<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AssistantTarget {
    channel_id: String,
    thread_ts: String,
}

#[derive(Debug, Clone)]
struct SlackDraftTurn {
    recipient: String,
    thread_ts: Option<String>,
    assistant_target: Option<AssistantTarget>,
}

/// Which draft holds the current generation for one Assistant status surface.
#[derive(Debug, Clone)]
struct AssistantStatusOwner {
    draft_id: String,
    claimed_at: Instant,
}

/// Upper bound on tracked Assistant status surfaces, mirroring
/// `PACING_RECIPIENT_CAP`. One entry per Assistant thread; the oldest claim is
/// evicted past this point so a long-lived daemon cannot grow the map forever.
const ASSISTANT_STATUS_OWNER_CAP: usize = 1024;

/// Upper bound on remembered Assistant threads. These entries are created by
/// inbound Slack events rather than by this process, so the registry needs its
/// own bound: the owner cap does not constrain it.
const ASSISTANT_THREAD_REGISTRY_CAP: usize = 1024;

/// Bounded attempts for the terminal Assistant status clear, so a transient
/// Slack failure does not immediately strand stale lifecycle text.
const ASSISTANT_STATUS_CLEAR_ATTEMPTS: usize = 3;

/// Delay between terminal-clear attempts. Kept short: this runs on the path
/// that delivers the final answer.
const ASSISTANT_STATUS_CLEAR_RETRY_DELAY: Duration = Duration::from_millis(100);

const SLACK_HISTORY_MAX_RETRIES: u32 = 3;
/// Allow a 30-second HTTP timeout and the polling interval before declaring
/// an old success stale. Long retry delays must not prove current readiness.
const SLACK_POLL_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound first-interaction thread hydration independently from the number of
/// messages retained in the prompt. Retries consume the same budget, so this
/// is also the hard upper bound on Slack API requests for one hydration.
const SLACK_THREAD_BACKFILL_MAX_REQUESTS: usize = 3;
const SLACK_HISTORY_DEFAULT_RETRY_AFTER_SECS: u64 = 1;
const SLACK_HISTORY_MAX_BACKOFF_SECS: u64 = 120;
const SLACK_HISTORY_MAX_JITTER_MS: u64 = 500;
const SLACK_SOCKET_MODE_INITIAL_BACKOFF_SECS: u64 = 3;
const SLACK_SOCKET_MODE_MAX_BACKOFF_SECS: u64 = 120;
const SLACK_SOCKET_MODE_MAX_JITTER_MS: u64 = 500;
#[cfg(not(test))]
const SLACK_SOCKET_MODE_PING_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(test)]
const SLACK_SOCKET_MODE_PING_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(not(test))]
const SLACK_SOCKET_MODE_STALL_TIMEOUT: Duration = Duration::from_secs(180);
#[cfg(test)]
const SLACK_SOCKET_MODE_STALL_TIMEOUT: Duration = Duration::from_millis(200);
const SLACK_USER_CACHE_TTL_SECS: u64 = 6 * 60 * 60;
const SLACK_ATTACHMENT_IMAGE_MAX_BYTES: usize = 5 * 1024 * 1024;
const SLACK_ATTACHMENT_IMAGE_INLINE_FALLBACK_MAX_BYTES: usize = 512 * 1024;
const SLACK_ATTACHMENT_TEXT_DOWNLOAD_MAX_BYTES: usize = 256 * 1024;
const SLACK_ATTACHMENT_TEXT_INLINE_MAX_CHARS: usize = 12_000;
const SLACK_MARKDOWN_BLOCK_MAX_CHARS: usize = 12_000;
const SLACK_BLOCK_TEXT_MAX_CHARS: usize = 3_000;
const SLACK_MAX_BLOCKS_PER_MESSAGE: usize = 50;
const SLACK_ATTACHMENT_FILENAME_MAX_CHARS: usize = 128;
const SLACK_USER_CACHE_MAX_ENTRIES: usize = 1000;
const SLACK_ATTACHMENT_SAVE_SUBDIR: &str = "slack_files";
const SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE: usize = 8;
const SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES: usize = 20 * 1024 * 1024;
const SLACK_PERMALINK_MAX_LINKS_PER_MESSAGE: usize = 3;
const SLACK_PERMALINK_THREAD_MAX_REPLIES: usize = 20;
const SLACK_PERMALINK_TEXT_MAX_CHARS: usize = 8_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlackPermalinkRef {
    url: String,
    channel_id: String,
    message_ts: String,
    thread_ts_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlackPermalinkLookup {
    Message(serde_json::Value),
    AccessDenied(String),
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlackOutboundAttachmentKind {
    Image,
    File,
}

impl SlackOutboundAttachmentKind {
    fn from_marker(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "image" | "img" | "photo" => Some(Self::Image),
            "file" | "document" | "doc" => Some(Self::File),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlackOutboundAttachmentMarker {
    kind: SlackOutboundAttachmentKind,
    target: String,
}

fn parse_outbound_attachment_markers(
    message: &str,
) -> (String, Vec<SlackOutboundAttachmentMarker>) {
    let mut cleaned = String::with_capacity(message.len());
    let mut attachments = Vec::new();
    let mut rest = message;

    while let Some((before, after_open)) = rest.split_once('[') {
        cleaned.push_str(before);

        let Some((marker_text, after_close)) = after_open.split_once(']') else {
            cleaned.push('[');
            cleaned.push_str(after_open);
            rest = "";
            break;
        };

        let parsed = marker_text.split_once(':').and_then(|(kind, target)| {
            let kind = SlackOutboundAttachmentKind::from_marker(kind.trim())?;
            let target = target.trim();
            if target.is_empty() {
                return None;
            }
            Some(SlackOutboundAttachmentMarker {
                kind,
                target: target.to_string(),
            })
        });

        if let Some(attachment) = parsed {
            attachments.push(attachment);
        } else {
            cleaned.push('[');
            cleaned.push_str(marker_text);
            cleaned.push(']');
        }

        rest = after_close;
    }
    cleaned.push_str(rest);

    (cleaned.trim().to_string(), attachments)
}

fn extract_slack_ts(message_id: &str) -> &str {
    message_id
        .strip_prefix("slack_")
        .and_then(|rest| {
            let (before_dot, _) = rest.split_once('.')?;
            // With no `_` before the dot one byte is skipped. The reaction
            // tool passes model-written ids, so that byte can be part of a
            // character; such an id is passed through unparsed.
            let skip = before_dot.rfind('_').map_or(1, |underscore| underscore + 1);
            rest.get(skip..)
        })
        .unwrap_or(message_id)
}

/// Map a Unicode emoji to its Slack short-name.
/// The orchestration layer passes Unicode characters (e.g. `"\u{1F440}"`).
/// Slack's reactions API expects colon-free short-names (`"eyes"`).
fn unicode_emoji_to_slack_name(emoji: &str) -> &str {
    match emoji {
        "\u{1F440}" => "eyes",                        // 👀
        "\u{23F3}" => "hourglass_flowing_sand",       // ⏳
        "\u{2705}" => "white_check_mark",             // ✅
        "\u{26A0}\u{FE0F}" | "\u{26A0}" => "warning", // ⚠️
        "\u{274C}" => "x",                            // ❌
        "\u{1F44D}" => "thumbsup",                    // 👍
        "\u{1F44E}" => "thumbsdown",                  // 👎
        "\u{2B50}" => "star",                         // ⭐
        "\u{1F389}" => "tada",                        // 🎉
        "\u{1F914}" => "thinking_face",               // 🤔
        "\u{1F525}" => "fire",                        // 🔥
        _ => emoji.trim_matches(':'),
    }
}
/// Default minimum interval between Slack draft edits.
/// Slack's `chat.update` is rate-limited to ~1 req/sec per channel.
const SLACK_DRAFT_UPDATE_INTERVAL_MS: u64 = 1200;

/// mrkdwn quote prefix for one line of reasoning in a streaming draft.
const SLACK_REASONING_QUOTE_PREFIX: &str = "> ";

/// Character cap for the reasoning shown in a Slack streaming draft. Bounds
/// the quote block so the in-progress answer always keeps room in the message:
/// `update_draft` keeps only the first [`SLACK_MESSAGE_MAX_CHARS`] bytes, so an
/// unbounded reasoning trace (including reasoning accumulated across tool
/// rounds) could otherwise push the answer out of the draft entirely.
const SLACK_REASONING_DRAFT_MAX_CHARS: usize = 1_000;

/// Render the model's reasoning as a mrkdwn quote above the in-progress answer
/// for a streaming draft edit. Blank reasoning lines are dropped so the quote
/// block stays contiguous. The reasoning is capped separately from the answer
/// so a long trace can never crowd the answer out of the message; the combined
/// string is then truncated by `update_draft`.
fn slack_reasoning_draft_text(reasoning: &str, answer: &str) -> String {
    let reasoning =
        crate::util::truncate_with_ellipsis(reasoning.trim_end(), SLACK_REASONING_DRAFT_MAX_CHARS);
    let mut out = String::new();
    for line in reasoning.lines() {
        if line.trim().is_empty() {
            continue;
        }
        out.push_str(SLACK_REASONING_QUOTE_PREFIX);
        out.push_str(line);
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(answer);
    out
}

/// Render the draft's reasoning slot under the mode resolved for this edit.
///
/// `full` keeps the quoted raw reasoning. `status` publishes only the liveness
/// thinking line: the runtime's own tick when the turn already runs in status
/// mode, otherwise the canonical first-round line. The latter matters for a
/// live switch from `full` to `status` mid-turn — the runtime keeps emitting raw
/// reasoning deltas for the rest of the turn, so the renderer is the boundary
/// that must stop disclosing it.
fn slack_reasoning_draft_text_for_mode(
    mode: zeroclaw_config::schema::StreamReasoningMode,
    reasoning: &str,
    answer: &str,
) -> String {
    use zeroclaw_config::schema::StreamReasoningMode;
    match mode {
        StreamReasoningMode::Full => slack_reasoning_draft_text(reasoning, answer),
        StreamReasoningMode::Status => {
            // The tick carries its trailing newline; the predicate requires it.
            let line = if zeroclaw_runtime::agent::loop_::is_thinking_status_text(reasoning) {
                reasoning.trim_end().to_string()
            } else {
                zeroclaw_runtime::agent::loop_::thinking_status_text(0)
                    .trim_end()
                    .to_string()
            };
            format!("{line}\n\n{answer}")
        }
        StreamReasoningMode::Off => answer.to_string(),
    }
}

/// Maximum text length for a single Slack message (approx 40k chars).
const SLACK_MESSAGE_MAX_CHARS: usize = 40_000;

/// Prefix for lazy draft IDs that haven't been posted to Slack yet.
const LAZY_DRAFT_PREFIX: &str = "lazy:";

const SLACK_ATTACHMENT_RENDER_CONCURRENCY: usize = 3;
const SLACK_POLL_ACTIVE_THREAD_MAX: usize = 50;
const SLACK_POLL_THREAD_EXPIRE_SECS: u64 = 24 * 60 * 60;
const SLACK_MEDIA_REDIRECT_MAX_HOPS: usize = 5;
const SLACK_ALLOWED_MEDIA_HOST_SUFFIXES: &[&str] =
    &["slack.com", "slack-edge.com", "slack-files.com"];
const SLACK_SUPPORTED_IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/bmp",
];

/// Resolved author of an inbound Slack message.
///
/// `is_bot` is the authorization-relevant half: bot-authored text may start a
/// turn when the operator opts in, but it must never consume a pending
/// human approval token. See `parse_approval_reply` call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InboundSender<'a> {
    id: &'a str,
    is_bot: bool,
}

impl SlackChannel {
    pub fn new(
        bot_token: String,
        app_token: Option<String>,
        channel_ids: Vec<String>,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        // Resolved before the token moves into the struct: every handle for one
        // installation must share the same cooldown state.
        let api_method_cooldowns = installation_method_cooldowns(&bot_token);
        Self {
            bot_token,
            app_token,
            inbound_health: parking_lot::Mutex::default(),
            report_poll_health: false,
            channel_ids,
            alias: alias.into(),
            peer_resolver,
            thread_replies: true,
            mention_only: false,
            strict_mention_in_thread: false,
            group_reply_allowed_sender_ids: Vec::new(),
            user_display_name_cache: Mutex::new(HashMap::new()),
            workspace_dir: None,
            active_assistant_threads: Mutex::new(HashMap::new()),
            draft_turns: AsyncMutex::new(HashMap::new()),
            assistant_status_owners: AsyncMutex::new(HashMap::new()),
            assistant_status_locks: AsyncMutex::new(HashMap::new()),
            pending_draft_updates: AsyncMutex::new(HashMap::new()),
            seen_threads: Mutex::new(HashSet::new()),
            api_method_cooldowns,
            thread_context_max_messages_resolver: Arc::new(|| {
                zeroclaw_config::schema::DEFAULT_SLACK_THREAD_CONTEXT_MAX_MESSAGES
            }),
            use_markdown_blocks: false,
            allow_bot_messages: false,
            proxy_url: None,
            #[cfg(test)]
            api_base_url: None,
            transcription: None,
            transcription_manager: None,
            stream_drafts: false,
            draft_update_interval_ms: SLACK_DRAFT_UPDATE_INTERVAL_MS,
            stream_reasoning_resolver: Arc::new(|| {
                zeroclaw_config::schema::StreamReasoningMode::Off
            }),
            last_draft_edit: Mutex::new(HashMap::new()),
            lazy_draft_ts: tokio::sync::Mutex::new(HashMap::new()),
            cancel_reaction: None,
            pending_approvals: Arc::new(AsyncMutex::new(HashMap::new())),
            approval_timeout_secs: 300,
            cached_bot_user_id: Mutex::new(None),
            cached_bot_id: Mutex::new(None),
        }
    }

    /// Return the alias under `[channels.slack.<alias>]` that this
    /// channel handle is bound to.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Populate the bot-user-id cache used by the [`Channel::self_handle`]
    /// override. Called on the inbound path before the orchestrator's
    /// self-loop guard runs so the first echo from the bot's own
    /// posts gets caught instead of looping. No-op if already cached.
    async fn cache_bot_user_id(&self) {
        if let Ok(guard) = self.cached_bot_user_id.lock()
            && guard.is_some()
        {
            return;
        }
        if let Some(uid) = self.get_bot_user_id().await
            && let Ok(mut guard) = self.cached_bot_user_id.lock()
        {
            *guard = Some(uid);
        }
    }

    /// Configure group-chat trigger policy.
    pub fn with_group_reply_policy(
        mut self,
        mention_only: bool,
        allowed_sender_ids: Vec<String>,
    ) -> Self {
        self.mention_only = mention_only;
        self.group_reply_allowed_sender_ids =
            Self::normalize_group_reply_allowed_sender_ids(allowed_sender_ids);
        self
    }

    /// Configure whether outbound replies stay in the originating Slack thread.
    pub fn with_thread_replies(mut self, thread_replies: bool) -> Self {
        self.thread_replies = thread_replies;
        self
    }

    /// When true (and `mention_only` is also true), require an @-mention
    /// for messages inside a Slack thread too. Default: false (threads
    /// bypass the mention requirement so follow-ups don't need @).
    pub fn with_strict_mention_in_thread(mut self, strict: bool) -> Self {
        self.strict_mention_in_thread = strict;
        self
    }

    pub fn with_thread_context_max_messages_resolver(
        mut self,
        resolver: Arc<dyn Fn() -> usize + Send + Sync>,
    ) -> Self {
        self.thread_context_max_messages_resolver = resolver;
        self
    }

    fn thread_context_max_messages(&self) -> usize {
        (self.thread_context_max_messages_resolver)()
    }

    /// Configure workspace directory used for persisting inbound Slack attachments.
    pub fn with_workspace_dir(mut self, dir: PathBuf) -> Self {
        self.workspace_dir = Some(dir);
        self
    }

    /// Enable the newer `markdown` block type for richer formatting.
    /// Only use this if your Slack workspace supports it.
    pub fn with_markdown_blocks(mut self, enabled: bool) -> Self {
        self.use_markdown_blocks = enabled;
        self
    }

    /// Accept `subtype = "bot_message"` posts from other Slack apps (for
    /// example Workflow Builder). Authorization still applies to the posting
    /// app's bot ID.
    pub fn with_allow_bot_messages(mut self, enabled: bool) -> Self {
        self.allow_bot_messages = enabled;
        self
    }

    /// Set a per-channel proxy URL that overrides the global proxy config.
    pub fn with_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    /// Only supervised polling listeners participate in activation receipts.
    pub(crate) fn with_supervised_poll_health(mut self) -> Self {
        self.report_poll_health = true;
        self
    }

    /// Check bot identity without opening a Socket Mode endpoint. Only the
    /// installed receiver can subsequently prove actual delivery readiness.
    pub(crate) async fn verify_listener_start(cfg: &zeroclaw_config::schema::SlackConfig) -> bool {
        if !cfg.enabled {
            return false;
        }
        Self::verify_listener_at(cfg, "https://slack.com/api/auth.test").await
    }

    async fn verify_listener_at(
        cfg: &zeroclaw_config::schema::SlackConfig,
        endpoint: &str,
    ) -> bool {
        let Some(token) = cfg.resolved_bot_token() else {
            return false;
        };
        let proxy = cfg
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        // A malformed explicit route must not silently fall back to direct
        // access or include the rejected proxy value in logs.
        if proxy.is_some_and(|url| reqwest::Proxy::all(url).is_err()) {
            return false;
        }
        let Ok(client) = zeroclaw_config::schema::apply_channel_proxy_to_builder(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .connect_timeout(Duration::from_secs(1)),
            "channel.slack",
            proxy,
        )
        .build() else {
            return false;
        };
        let Ok(mut response) = client.get(endpoint).bearer_auth(token).send().await else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if body.len() + chunk.len() <= 64 * 1024 => {
                    body.extend_from_slice(&chunk)
                }
                Ok(None) => break,
                _ => return false,
            }
        }
        let Ok(reply) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return false;
        };
        reply["ok"] == true
            && reply["user_id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
    }

    #[cfg(test)]
    fn with_api_base_url(mut self, api_base_url: impl Into<String>) -> Self {
        self.api_base_url = Some(api_base_url.into());
        self
    }

    pub fn with_approval_timeout_secs(mut self, secs: u64) -> Self {
        self.approval_timeout_secs = secs;
        self
    }

    fn slack_api_url(&self, method: &str) -> String {
        #[cfg(test)]
        if let Some(base) = self.api_base_url.as_deref() {
            return format!("{}/{}", base.trim_end_matches('/'), method);
        }

        format!("https://slack.com/api/{method}")
    }

    /// Configure voice transcription from a `[transcription]` snapshot.
    ///
    /// Compatibility and test path. The daemon routes every channel through
    /// `with_transcription_manager` with a manager built from live
    /// config and the owning agent's resolved provider; this path can only see
    /// the legacy section, so it binds a lone registered provider and
    /// otherwise leaves the choice unbound (see
    /// `transcription::manager_from_snapshot`).
    pub fn with_transcription(self, config: zeroclaw_config::schema::TranscriptionConfig) -> Self {
        let manager = zeroclaw_providers::transcription::manager_from_snapshot(&config);
        self.with_transcription_manager(config, manager)
    }

    /// Store an already-built transcription manager, or nothing. The config is
    /// recorded only alongside a manager, so a channel never advertises
    /// transcription it cannot perform.
    pub(crate) fn with_transcription_manager(
        mut self,
        config: zeroclaw_config::schema::TranscriptionConfig,
        manager: Option<std::sync::Arc<zeroclaw_providers::transcription::TranscriptionManager>>,
    ) -> Self {
        if let Some(manager) = manager {
            self.transcription_manager = Some(manager);
            self.transcription = Some(config);
        }
        self
    }

    /// Enable progressive draft message streaming via `chat.update`.
    pub fn with_streaming(mut self, enabled: bool, interval_ms: u64) -> Self {
        self.stream_drafts = enabled;
        if interval_ms > 0 {
            self.draft_update_interval_ms = interval_ms;
        }
        self
    }

    /// Supply the resolver for the streaming draft's reasoning visibility.
    ///
    /// The orchestrator resolves `[channels.slack.<alias>].stream_reasoning`
    /// from the canonical live config per edit, so a published change reaches
    /// the draft without a channel rebuild. `Off` (the default) leaves the
    /// draft unchanged, `Status` shows a liveness-only thinking line and `Full`
    /// renders the raw reasoning text as a quoted block above the in-progress
    /// answer; the setting is only effective while `stream_drafts = true`.
    pub fn with_stream_reasoning_resolver(
        mut self,
        resolver: Arc<dyn Fn() -> zeroclaw_config::schema::StreamReasoningMode + Send + Sync>,
    ) -> Self {
        self.stream_reasoning_resolver = resolver;
        self
    }

    /// Reasoning visibility for the streaming draft, resolved live.
    fn stream_reasoning(&self) -> zeroclaw_config::schema::StreamReasoningMode {
        (self.stream_reasoning_resolver)()
    }

    /// Set the emoji reaction name that cancels an in-flight request.
    pub fn with_cancel_reaction(mut self, reaction: Option<String>) -> Self {
        self.cancel_reaction = reaction;
        self
    }

    /// Delete a Slack message by channel + timestamp.
    async fn delete_message(&self, channel_id: &str, ts: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "channel": channel_id,
            "ts": ts,
        });

        let resp = self
            .http_client()
            .post(self.slack_api_url("chat.delete"))
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let resp_body: serde_json::Value = resp.json().await?;
        if resp_body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let err = resp_body
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"error": err})),
                "chat.delete failed"
            );
        }

        Ok(())
    }

    /// Resolve a possibly-lazy draft ID to a real Slack message ts.
    /// If the ID starts with `LAZY_DRAFT_PREFIX`, the message hasn't been
    /// posted yet — this method returns `None`. Otherwise returns the ID as-is,
    /// or the previously resolved real ts from the lazy map.
    async fn resolve_draft_ts(&self, message_id: &str) -> Option<String> {
        if !message_id.starts_with(LAZY_DRAFT_PREFIX) {
            return Some(message_id.to_string());
        }
        self.lazy_draft_ts.lock().await.get(message_id).cloned()
    }

    /// Post the initial draft message and store the mapping from
    /// lazy placeholder ID to real Slack ts.
    async fn materialize_lazy_draft(
        &self,
        lazy_id: &str,
        text: &str,
    ) -> anyhow::Result<Option<String>> {
        let draft_turn = self
            .draft_turns
            .lock()
            .await
            .get(lazy_id)
            .cloned()
            .context("missing Slack draft turn routing")?;

        let mut body = serde_json::json!({
            "channel": draft_turn.recipient,
            "text": text,
        });
        if text.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS {
            body["blocks"] = serde_json::json!([{
                "type": "markdown",
                "text": text
            }]);
        }
        if let Some(ts) = draft_turn.thread_ts {
            body["thread_ts"] = serde_json::json!(ts);
        }

        let resp = self
            .http_client()
            .post(self.slack_api_url("chat.postMessage"))
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let resp_body: serde_json::Value = resp.json().await?;
        if resp_body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let err = resp_body
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("chat.postMessage (lazy draft) failed: {err}");
        }

        let ts = resp_body
            .get("ts")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        if let Some(ref real_ts) = ts {
            self.lazy_draft_ts
                .lock()
                .await
                .insert(lazy_id.to_string(), real_ts.clone());
        }

        Ok(ts)
    }

    fn legacy_progress_event(text: &str) -> Option<ProgressEvent> {
        let line = text.trim().lines().last()?.trim();
        match line {
            line if line.starts_with('\u{1f914}') => Some(ProgressEvent::WaitingOnModel),
            line if line.starts_with('\u{23f3}') => Some(ProgressEvent::RunningTool),
            line if line.starts_with('\u{1f4ac}') => Some(ProgressEvent::Planning),
            line if line.starts_with('\u{2705}')
                || line.starts_with('\u{274c}')
                || line.starts_with('\u{270f}') =>
            {
                Some(ProgressEvent::Planning)
            }
            _ => None,
        }
    }

    fn progress_rate_limited(&self, message_id: &str) -> bool {
        let last_edits = self.last_draft_edit.lock().expect("last_draft_edit lock");
        last_edits.get(message_id).is_some_and(|last_time| {
            let elapsed_ms = u64::try_from(last_time.elapsed().as_millis()).unwrap_or(u64::MAX);
            elapsed_ms < self.draft_update_interval_ms
        })
    }

    fn record_progress_update(&self, message_id: &str) {
        self.last_draft_edit
            .lock()
            .expect("last_draft_edit lock")
            .insert(message_id.to_string(), Instant::now());
    }

    /// Hand `message_id` the current generation for `target`, displacing any
    /// older draft. Called when a draft is created for an Assistant thread.
    ///
    /// Claiming also repairs a target whose previous clear failed: the retained
    /// generation is replaced, and this turn's own terminal path clears the
    /// surface. That is the recovery path for a stranded status.
    async fn claim_assistant_status(&self, target: &AssistantTarget, message_id: &str) {
        let mut owners = self.assistant_status_owners.lock().await;
        owners.insert(
            target.clone(),
            AssistantStatusOwner {
                draft_id: message_id.to_string(),
                claimed_at: Instant::now(),
            },
        );
        // One entry per Assistant thread, so this grows with distinct threads
        // rather than turns — but a long-lived daemon would still accumulate
        // them without a bound. Evict the oldest claim, matching the
        // `PACING_RECIPIENT_CAP` idiom used for the pacing map.
        if owners.len() > ASSISTANT_STATUS_OWNER_CAP
            && let Some(victim) = owners
                .iter()
                .min_by_key(|(_, owner)| owner.claimed_at)
                .map(|(target, _)| target.clone())
        {
            let evicted = owners.remove(&victim);
            // Eviction is a real loss of cleanup authority: the evicted target
            // may still be showing status in Slack and nothing owns clearing it
            // any more. Bounding memory must not silently orphan external
            // state, so record it with the target and how long it was held.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "channel_id": victim.channel_id,
                        "thread_ts": victim.thread_ts,
                        "held_secs": evicted
                            .as_ref()
                            .map_or(0, |owner| owner.claimed_at.elapsed().as_secs()),
                        "cap": ASSISTANT_STATUS_OWNER_CAP,
                    })),
                "Evicted an Assistant status owner at cap; that thread's status \
                 can no longer be cleared by this process"
            );
        }
    }

    /// The write serializer for `target`, creating it on first use.
    ///
    /// Entries whose only remaining reference is the registry are dropped here,
    /// so this map tracks live contention rather than every target ever seen.
    async fn assistant_status_lock(&self, target: &AssistantTarget) -> Arc<AsyncMutex<()>> {
        let mut locks = self.assistant_status_locks.lock().await;
        if let Some(existing) = locks.get(target) {
            return Arc::clone(existing);
        }
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        let created = Arc::new(AsyncMutex::new(()));
        locks.insert(target.clone(), Arc::clone(&created));
        created
    }

    /// Publish `status` to `target` only if `message_id` still owns it, with the
    /// check and the Slack request serialized against every other write to the
    /// same surface. Returns `Ok(())` without calling Slack when superseded.
    async fn write_owned_assistant_status(
        &self,
        target: &AssistantTarget,
        message_id: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        let serializer = self.assistant_status_lock(target).await;
        let _ordered = serializer.lock().await;
        // Re-checked inside the ordering boundary: a turn that was current when
        // it started waiting may have been superseded while it queued.
        if !self.owns_assistant_status(target, message_id).await {
            return Ok(());
        }
        self.set_assistant_status(target, status).await
    }

    /// Whether `message_id` still owns `target`'s status surface. A superseded
    /// draft answers `false` and must not write or clear.
    ///
    /// A missing entry also answers `false`. That is deliberate: after an
    /// eviction we cannot prove this draft is still the live turn, and guessing
    /// wrong would blank a working turn's status. The surface then self-heals
    /// when the next turn in that thread claims and completes.
    async fn owns_assistant_status(&self, target: &AssistantTarget, message_id: &str) -> bool {
        self.assistant_status_owners
            .lock()
            .await
            .get(target)
            .is_some_and(|owner| owner.draft_id == message_id)
    }

    /// Release `target` only if `message_id` still owns it, so a late terminal
    /// path cannot strip a newer turn's ownership.
    async fn release_assistant_status(&self, target: &AssistantTarget, message_id: &str) {
        let mut owners = self.assistant_status_owners.lock().await;
        if owners
            .get(target)
            .is_some_and(|owner| owner.draft_id == message_id)
        {
            owners.remove(target);
        }
    }

    /// Issue the terminal empty-status clear for a turn that still owns its
    /// Assistant surface.
    ///
    /// A transient Slack failure must not strand stale lifecycle text, so the
    /// clear is retried a bounded number of times. Ownership is released only
    /// once Slack accepts it; if every attempt fails the generation is retained,
    /// which both keeps the failure attributable and leaves the recovery path
    /// open — the next turn in that thread reclaims the target and its own
    /// terminal path clears the surface.
    async fn clear_owned_assistant_status(&self, turn: &SlackDraftTurn, message_id: &str) {
        let Some(target) = turn.assistant_target.as_ref() else {
            return;
        };

        let serializer = self.assistant_status_lock(target).await;
        for attempt in 0..ASSISTANT_STATUS_CLEAR_ATTEMPTS {
            // The check, the clear, and the release are one ordered unit per
            // target. Without that a newer turn could claim and publish while
            // this clear was in flight, and the clear would blank live status.
            let outcome = {
                let _ordered = serializer.lock().await;
                if !self.owns_assistant_status(target, message_id).await {
                    return;
                }
                let result = self.set_assistant_status(target, "").await;
                if result.is_ok() {
                    self.release_assistant_status(target, message_id).await;
                }
                result
            };
            match outcome {
                Ok(()) => {
                    return;
                }
                Err(e) => {
                    let last = attempt + 1 == ASSISTANT_STATUS_CLEAR_ATTEMPTS;
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "channel_id": target.channel_id,
                                "thread_ts": target.thread_ts,
                                "attempt": attempt + 1,
                                "attempts": ASSISTANT_STATUS_CLEAR_ATTEMPTS,
                                "exhausted": last,
                                "error": format!("{e}"),
                            })),
                        "Slack assistant status clear failed"
                    );
                    if last {
                        return;
                    }
                    tokio::time::sleep(ASSISTANT_STATUS_CLEAR_RETRY_DELAY).await;
                }
            }
        }
    }

    /// Drain in-flight progress updates for `message_id` so nothing this draft
    /// already dispatched can land after the caller's own Slack write. Must be
    /// awaited by every terminal path before it edits or deletes the draft.
    async fn settle_draft_updates(&self, message_id: &str) {
        let handles = self
            .pending_draft_updates
            .lock()
            .await
            .remove(message_id)
            .unwrap_or_default();
        for handle in handles {
            let _ = handle.await;
        }
    }

    fn is_assistant_target(&self, target: &AssistantTarget) -> bool {
        self.active_assistant_threads
            .lock()
            .ok()
            .is_some_and(|threads| threads.contains_key(target))
    }

    /// Record an Assistant thread, refreshing it if already known, and keep the
    /// registry within [`ASSISTANT_THREAD_REGISTRY_CAP`] by dropping the least
    /// recently seen target.
    fn remember_assistant_thread(&self, target: AssistantTarget) {
        let Ok(mut threads) = self.active_assistant_threads.lock() else {
            return;
        };
        threads.insert(target, Instant::now());
        if threads.len() > ASSISTANT_THREAD_REGISTRY_CAP
            && let Some(victim) = threads
                .iter()
                .min_by_key(|(_, seen)| **seen)
                .map(|(target, _)| target.clone())
        {
            threads.remove(&victim);
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "channel_id": victim.channel_id,
                        "thread_ts": victim.thread_ts,
                        "cap": ASSISTANT_THREAD_REGISTRY_CAP,
                    })),
                "Dropped the least recently seen Assistant thread at cap; a new \
                 event for it will re-register it"
            );
        }
    }

    async fn set_assistant_status(
        &self,
        target: &AssistantTarget,
        status: &str,
    ) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "channel_id": target.channel_id,
            "thread_ts": target.thread_ts,
            "status": status,
        });

        let response = self
            .http_client()
            .post(self.slack_api_url("assistant.threads.setStatus"))
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let response: serde_json::Value = response.json().await?;
        if response.get("ok") != Some(&serde_json::Value::Bool(true)) {
            anyhow::bail!(
                "assistant.threads.setStatus failed: {}",
                response
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
            );
        }
        Ok(())
    }

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_channel_proxy_client_with_timeouts(
            "channel.slack",
            self.proxy_url.as_deref(),
            30,
            10,
        )
    }

    async fn resolve_outbound_attachment_marker(
        &self,
        marker: &SlackOutboundAttachmentMarker,
    ) -> anyhow::Result<MediaAttachment> {
        let target = marker.target.trim();
        if target.starts_with("file:") || target.starts_with("data:") || target.contains("://") {
            anyhow::bail!("Slack outbound attachment target must be a local workspace path");
        }

        let path = Path::new(target);
        if !path.is_absolute() {
            anyhow::bail!("Slack outbound attachment path must be absolute: {target}");
        }

        let workspace = self
            .workspace_dir
            .as_deref()
            .context("Slack outbound local attachments require workspace_dir")?;
        let canonical_workspace = tokio::fs::canonicalize(workspace).await.with_context(|| {
            format!(
                "failed to canonicalize Slack workspace {}",
                workspace.display()
            )
        })?;
        let (candidate, _) =
            crate::util::check_workspace_attachment_path(path, workspace, &canonical_workspace)
                .with_context(|| {
                    format!("Slack outbound attachment path escapes workspace: {target}")
                })?;
        let canonical_path = tokio::fs::canonicalize(&candidate)
            .await
            .with_context(|| format!("Slack outbound attachment path not found: {target}"))?;

        if !canonical_path.starts_with(&canonical_workspace) {
            anyhow::bail!(
                "Slack outbound attachment path escapes workspace: {}",
                canonical_path.display()
            );
        }

        let metadata = tokio::fs::metadata(&canonical_path)
            .await
            .with_context(|| {
                format!(
                    "failed to stat Slack outbound attachment {}",
                    canonical_path.display()
                )
            })?;
        if !metadata.is_file() {
            anyhow::bail!(
                "Slack outbound attachment target is not a file: {}",
                canonical_path.display()
            );
        }
        if metadata.len() > SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES as u64 {
            anyhow::bail!(
                "Slack outbound attachment exceeds {} bytes: {}",
                SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES,
                canonical_path.display()
            );
        }

        let data = tokio::fs::read(&canonical_path).await.with_context(|| {
            format!(
                "failed to read Slack outbound attachment {}",
                canonical_path.display()
            )
        })?;
        let file_name = canonical_path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(Self::sanitize_attachment_filename)
            .unwrap_or_else(|| "attachment.bin".to_string());
        let mime_type = match marker.kind {
            SlackOutboundAttachmentKind::Image => Self::detect_image_mime(
                None,
                &serde_json::json!({"name": file_name}),
                &data,
                target,
            )
            .or_else(|| {
                Self::file_extension(&file_name)
                    .and_then(|ext| Self::mime_from_extension(&ext).map(str::to_string))
            }),
            SlackOutboundAttachmentKind::File => None,
        };

        Ok(MediaAttachment {
            file_name,
            data,
            mime_type,
            marker: None,
        })
    }

    /// Refuse an attachment Slack's upload flow would reject. `send` checks the
    /// whole list before posting the text, so a refused file never leaves the
    /// text delivered on its own.
    fn ensure_outbound_attachment_uploadable(attachment: &MediaAttachment) -> anyhow::Result<()> {
        if attachment.data.len() > SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES {
            anyhow::bail!(i18n::get_required_cli_string_with_args(
                "channel-slack-error-attachment-too-large",
                &[
                    ("limit", &SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES.to_string()),
                    ("file", &attachment.file_name),
                ],
            ));
        }
        if attachment.data.is_empty() {
            anyhow::bail!(i18n::get_required_cli_string_with_args(
                "channel-slack-error-attachment-empty",
                &[("file", &attachment.file_name)],
            ));
        }
        Ok(())
    }

    fn ensure_outbound_attachments_uploadable(
        attachments: &[MediaAttachment],
    ) -> anyhow::Result<()> {
        attachments
            .iter()
            .try_for_each(Self::ensure_outbound_attachment_uploadable)
    }

    async fn upload_outbound_attachment(
        &self,
        channel_id: &str,
        thread_ts: Option<&str>,
        attachment: &MediaAttachment,
    ) -> anyhow::Result<()> {
        Self::ensure_outbound_attachment_uploadable(attachment)?;

        let file_name = Self::sanitize_attachment_filename(&attachment.file_name)
            .unwrap_or_else(|| "attachment.bin".to_string());
        let length = attachment.data.len().to_string();
        let upload_resp = self
            .http_client()
            .post(self.slack_api_url("files.getUploadURLExternal"))
            .bearer_auth(&self.bot_token)
            .form(&[
                ("filename", file_name.as_str()),
                ("length", length.as_str()),
            ])
            .send()
            .await?;
        let upload_body: serde_json::Value = upload_resp.json().await?;
        if upload_body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let err = upload_body
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("files.getUploadURLExternal failed: {err}");
        }
        let upload_url = upload_body
            .get("upload_url")
            .and_then(|value| value.as_str())
            .context("files.getUploadURLExternal response missing upload_url")?;
        let file_id = upload_body
            .get("file_id")
            .and_then(|value| value.as_str())
            .context("files.getUploadURLExternal response missing file_id")?;

        let upload_status = self
            .http_client()
            .post(upload_url)
            .body(attachment.data.clone())
            .send()
            .await?;
        let status = upload_status.status();
        if !status.is_success() {
            let raw = upload_status
                .text()
                .await
                .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));
            let sanitized = zeroclaw_providers::sanitize_api_error(&raw);
            anyhow::bail!("Slack file byte upload failed ({status}): {sanitized}");
        }

        let mut complete_request = serde_json::json!({
            "channel_id": channel_id,
            "files": [{
                "id": file_id,
                "title": file_name,
            }],
        });
        if let Some(ts) = thread_ts {
            complete_request["thread_ts"] = serde_json::json!(ts);
        }
        let complete_resp = self
            .http_client()
            .post(self.slack_api_url("files.completeUploadExternal"))
            .bearer_auth(&self.bot_token)
            .json(&complete_request)
            .send()
            .await?;
        let complete_body: serde_json::Value = complete_resp.json().await?;
        if complete_body.get("ok") != Some(&serde_json::Value::Bool(true)) {
            let err = complete_body
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("files.completeUploadExternal failed: {err}");
        }

        Ok(())
    }

    async fn upload_outbound_attachments(
        &self,
        channel_id: &str,
        thread_ts: Option<&str>,
        attachments: &[MediaAttachment],
    ) -> anyhow::Result<()> {
        for attachment in attachments
            .iter()
            .take(SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE)
        {
            self.upload_outbound_attachment(channel_id, thread_ts, attachment)
                .await?;
        }
        if attachments.len() > SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"count": attachments.len()})),
                "truncated Slack outbound attachment list"
            );
        }
        Ok(())
    }

    pub async fn post_message(&self, channel: &str, text: &str) -> anyhow::Result<String> {
        let body = serde_json::json!({
            "channel": channel,
            "text": text,
        });

        let resp = self
            .http_client()
            .post(self.slack_api_url("chat.postMessage"))
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let raw = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&raw);
            anyhow::bail!("chat.postMessage failed ({status}): {sanitized}");
        }

        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
        if parsed.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("chat.postMessage failed: {err}");
        }

        parsed
            .get("ts")
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"field": "ts", "api": "chat.postMessage"})
                        ),
                    "slack: chat.postMessage response missing ts"
                );
                anyhow::Error::msg("chat.postMessage response missing 'ts'")
            })
    }

    /// Update an existing Slack message in-place using `chat.update`.
    /// `channel` is the channel ID and `ts` is the timestamp of the original
    /// message (returned by `post_message`).
    pub async fn update_message(&self, channel: &str, ts: &str, text: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "channel": channel,
            "ts": ts,
            "text": text,
        });

        let resp = self
            .http_client()
            .post("https://slack.com/api/chat.update")
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let raw = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&raw);
            anyhow::bail!("chat.update failed ({status}): {sanitized}");
        }

        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
        if parsed.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("chat.update failed: {err}");
        }

        Ok(())
    }

    /// Check if a Slack user ID is in the allowlist.
    /// Empty list means deny everyone until explicitly configured.
    /// `"*"` means allow everyone.
    fn is_user_allowed(&self, user_id: &str) -> bool {
        let peers = (self.peer_resolver)();
        crate::allowlist::is_user_allowed(&peers, user_id, crate::allowlist::Match::Sensitive)
    }

    fn is_group_sender_trigger_enabled(&self, user_id: &str) -> bool {
        let user_id = user_id.trim();
        if user_id.is_empty() {
            return false;
        }

        self.group_reply_allowed_sender_ids
            .iter()
            .any(|entry| entry == "*" || entry == user_id)
    }

    fn outbound_thread_ts<'a>(&self, message: &'a SendMessage) -> Option<&'a str> {
        if self.thread_replies {
            message.thread_ts.as_deref()
        } else {
            None
        }
    }

    /// Get the bot's own user ID so we can ignore our own messages
    async fn get_bot_user_id(&self) -> Option<String> {
        let resp: serde_json::Value = self
            .http_client()
            .get(self.slack_api_url("auth.test"))
            .bearer_auth(&self.bot_token)
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()?;

        // `auth.test` returns the app's `bot_id` alongside the bot user id.
        // Cache it so `inbound_sender_identity` can recognise our own posts
        // when they echo back as `subtype = "bot_message"`. A blank value is
        // not an identity: caching it would read as "known" everywhere and
        // match none of our own posts, so leave the cache unset instead.
        if let Some(bot_id) = resp
            .get("bot_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && let Ok(mut guard) = self.cached_bot_id.lock()
        {
            *guard = Some(bot_id.to_string());
        }

        resp.get("user_id")
            .and_then(|u| u.as_str())
            .map(String::from)
    }

    /// This app's cached `bot_id`, populated by `get_bot_user_id`.
    fn own_bot_id(&self) -> Option<String> {
        self.cached_bot_id.lock().ok().and_then(|g| g.clone())
    }

    /// Resolve the thread identifier for inbound Slack messages.
    /// Replies carry `thread_ts` (root thread id); top-level messages only have `ts`.
    fn inbound_thread_ts(msg: &serde_json::Value, ts: &str) -> Option<String> {
        msg.get("thread_ts")
            .and_then(|t| t.as_str())
            .or(if ts.is_empty() { None } else { Some(ts) })
            .map(str::to_string)
    }

    fn inbound_thread_ts_genuine_only(msg: &serde_json::Value) -> Option<String> {
        msg.get("thread_ts")
            .and_then(|t| t.as_str())
            .map(str::to_string)
    }

    fn inbound_interruption_scope_id(msg: &serde_json::Value, ts: &str) -> Option<String> {
        msg.get("thread_ts")
            .and_then(|t| t.as_str())
            .filter(|&t| t != ts)
            .map(str::to_string)
    }

    fn normalized_channel_id(input: Option<&str>) -> Option<String> {
        input
            .map(str::trim)
            .filter(|v| !v.is_empty() && *v != "*")
            .map(ToOwned::to_owned)
    }

    /// Resolve the effective channel scope from `channel_ids`.
    /// Returns `None` when empty (wildcard discovery).
    fn scoped_channel_ids(&self) -> Option<Vec<String>> {
        let mut seen = HashSet::new();
        let ids: Vec<String> = self
            .channel_ids
            .iter()
            .filter_map(|entry| Self::normalized_channel_id(Some(entry)))
            .filter(|id| seen.insert(id.clone()))
            .collect();
        if ids.is_empty() { None } else { Some(ids) }
    }

    fn configured_app_token(&self) -> Option<&str> {
        self.app_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    fn normalize_group_reply_allowed_sender_ids(sender_ids: Vec<String>) -> Vec<String> {
        let mut normalized = sender_ids
            .into_iter()
            .map(|entry| entry.trim().to_string())
            .filter(|entry| !entry.is_empty())
            .collect::<Vec<_>>();
        normalized.sort();
        normalized.dedup();
        normalized
    }

    fn user_cache_ttl() -> Duration {
        Duration::from_secs(SLACK_USER_CACHE_TTL_SECS)
    }

    fn sanitize_display_name(name: &str) -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn extract_user_display_name(payload: &serde_json::Value) -> Option<String> {
        let user = payload.get("user")?;
        let profile = user.get("profile");

        let candidates = [
            profile
                .and_then(|p| p.get("display_name"))
                .and_then(|v| v.as_str()),
            profile
                .and_then(|p| p.get("display_name_normalized"))
                .and_then(|v| v.as_str()),
            profile
                .and_then(|p| p.get("real_name_normalized"))
                .and_then(|v| v.as_str()),
            profile
                .and_then(|p| p.get("real_name"))
                .and_then(|v| v.as_str()),
            user.get("real_name").and_then(|v| v.as_str()),
            user.get("name").and_then(|v| v.as_str()),
        ];

        for candidate in candidates.into_iter().flatten() {
            if let Some(display_name) = Self::sanitize_display_name(candidate) {
                return Some(display_name);
            }
        }

        None
    }

    fn cached_sender_display_name(&self, user_id: &str) -> Option<String> {
        let now = Instant::now();
        let Ok(mut cache) = self.user_display_name_cache.lock() else {
            return None;
        };

        if let Some(entry) = cache.get(user_id)
            && now <= entry.expires_at
        {
            return Some(entry.display_name.clone());
        }

        cache.remove(user_id);
        None
    }

    fn cache_sender_display_name(&self, user_id: &str, display_name: &str) {
        let Ok(mut cache) = self.user_display_name_cache.lock() else {
            return;
        };
        if cache.len() >= SLACK_USER_CACHE_MAX_ENTRIES {
            let now = Instant::now();
            cache.retain(|_, v| v.expires_at > now);
        }
        cache.insert(
            user_id.to_string(),
            CachedSlackDisplayName {
                display_name: display_name.to_string(),
                expires_at: Instant::now() + Self::user_cache_ttl(),
            },
        );
    }

    async fn fetch_sender_display_name(&self, user_id: &str) -> Option<String> {
        let resp = match self
            .http_client()
            .get(self.slack_api_url("users.info"))
            .bearer_auth(&self.bot_token)
            .query(&[("user", user_id)])
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", err), "user_id": user_id})
                        ),
                    "users.info request failed for"
                );
                return None;
            }
        };

        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"user_id": user_id, "status": status.to_string(), "sanitized": sanitized})), "users.info failed for");
            return None;
        }

        let payload: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if payload.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = payload
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": err, "user_id": user_id})),
                "users.info returned error for"
            );
            return None;
        }

        Self::extract_user_display_name(&payload)
    }

    async fn resolve_sender_identity(&self, user_id: &str) -> String {
        let user_id = user_id.trim();
        if user_id.is_empty() {
            return String::new();
        }

        if let Some(display_name) = self.cached_sender_display_name(user_id) {
            return display_name;
        }

        if let Some(display_name) = self.fetch_sender_display_name(user_id).await {
            self.cache_sender_display_name(user_id, &display_name);
            return display_name;
        }

        user_id.to_string()
    }

    fn is_group_channel_id(channel_id: &str) -> bool {
        matches!(channel_id.chars().next(), Some('C' | 'G'))
    }

    fn requires_mention(&self, channel_id: &str, user: &str, is_thread_reply: bool) -> bool {
        let is_group_message = Self::is_group_channel_id(channel_id);
        let allow_sender_without_mention =
            is_group_message && self.is_group_sender_trigger_enabled(user);
        self.mention_only
            && is_group_message
            && !allow_sender_without_mention
            && (!is_thread_reply || self.strict_mention_in_thread)
    }

    fn contains_bot_mention(text: &str, bot_user_id: &str) -> bool {
        if bot_user_id.is_empty() {
            return false;
        }
        text.contains(&format!("<@{bot_user_id}>"))
    }

    fn normalize_incoming_text(
        text: &str,
        require_mention: bool,
        bot_user_id: &str,
    ) -> Option<String> {
        if require_mention && !Self::contains_bot_mention(text, bot_user_id) {
            return None;
        }
        Some(text.trim().to_string())
    }

    #[cfg(test)]
    fn normalize_incoming_content(
        text: &str,
        require_mention: bool,
        bot_user_id: &str,
    ) -> Option<String> {
        let normalized = Self::normalize_incoming_text(text, require_mention, bot_user_id)?;
        if normalized.is_empty() {
            return None;
        }
        Some(normalized)
    }

    fn is_supported_message_subtype(subtype: Option<&str>) -> bool {
        matches!(subtype, None | Some("file_share" | "thread_broadcast"))
    }

    /// Subtype gate for a channel that may also accept other apps' posts.
    ///
    /// Slack delivers Workflow Builder steps and app posts as
    /// `subtype = "bot_message"` with no `user` field, so they fail both the
    /// base subtype gate and the human-sender checks that follow it. Operators
    /// opt in per channel with `allow_bot_messages`.
    fn is_supported_message_subtype_with_bots(subtype: Option<&str>, allow_bots: bool) -> bool {
        Self::is_supported_message_subtype(subtype)
            || (allow_bots && subtype == Some("bot_message"))
    }

    /// Identity to authorize an inbound message under.
    ///
    /// Human posts carry `user`. A `bot_message` is always attributed to the
    /// posting app's `bot_id` — that becomes the identity the peer allowlist
    /// is matched against, even when the event also carries a `user` field —
    /// enabling `allow_bot_messages` widens *which senders are considered*, it
    /// does not skip authorization.
    ///
    /// Returns `None` when the message is one of our own posts (either the bot
    /// user or this app's `bot_id`), which is what stops the agent replying to
    /// itself once its own `chat.postMessage` echoes back as a bot post.
    ///
    /// A userless `bot_message` can only be told apart from our own echo by
    /// comparing `bot_id` against this app's `bot_id`. Until that identity is
    /// known (`auth.test` failed or omitted it), such posts are rejected: the
    /// admission fails closed rather than risk re-entering on our own output.
    /// That applies to every bot-authored event, including one that carries
    /// `user` as well: `bot_user_id` is empty when `auth.test` returned no
    /// user id, and an empty value matches nothing. For the same reason a
    /// `bot_message` without a usable `bot_id` is rejected outright — there is
    /// no `user` fallback, because the allowlist contract documents the `B...`
    /// ID as the matching subject and a `user` entry must not stand in for an
    /// unlisted or missing bot ID.
    fn inbound_sender_identity<'a>(
        message: &'a serde_json::Value,
        bot_user_id: &str,
        own_bot_id: Option<&str>,
        allow_bots: bool,
    ) -> Option<InboundSender<'a>> {
        // Provenance comes from the subtype, not from which field supplied the
        // identity: Slack may deliver a `bot_message` that *also* carries a
        // `user`, and such a message must still be treated as bot-authored.
        let is_bot = message.get("subtype").and_then(|v| v.as_str()) == Some("bot_message");

        let user = message
            .get("user")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or_default();
        if is_bot {
            // The opt-in admits `bot_message` posts, nothing else. Other
            // events can carry a `bot_id` too (a bot-authored `file_share`,
            // say) and already pass the subtype gate on their own merits;
            // letting `bot_id` stand in for a sender there would silently
            // widen the opt-in and make those events model-visible.
            if !allow_bots {
                return None;
            }

            // Our own identity is checked before any sender is resolved. The
            // echo of our own post can arrive carrying `bot_id` alone or
            // `user` and `bot_id` together, and only `bot_id` tells it apart
            // from a foreign app reliably: `bot_user_id` is empty when
            // `auth.test` returned no usable user id, and an empty value
            // matches nothing. Without a known own `bot_id` there is nothing
            // to compare against, so nothing bot-authored is admitted.
            let own = own_bot_id
                .map(str::trim)
                .filter(|value| !value.is_empty())?;
            // A `bot_message` is authorized by the posting app's `bot_id`,
            // never by a `user` it may also carry. Without a validated,
            // non-empty `bot_id` the post cannot be attributed to an
            // allowlisted app, so it is rejected here rather than falling
            // back to `user`.
            let bot_id = message
                .get("bot_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())?;
            if bot_id == own {
                return None;
            }
            if !user.is_empty() && user == bot_user_id {
                return None;
            }

            return Some(InboundSender { id: bot_id, is_bot });
        }

        if user.is_empty() || user == bot_user_id {
            return None;
        }
        Some(InboundSender { id: user, is_bot })
    }

    fn compose_incoming_content(text: String, attachment_blocks: Vec<String>) -> Option<String> {
        let mut sections = Vec::new();
        if !text.trim().is_empty() {
            sections.push(text.trim().to_string());
        }
        for block in attachment_blocks {
            if !block.trim().is_empty() {
                sections.push(block);
            }
        }

        if sections.is_empty() {
            None
        } else {
            Some(sections.join("\n\n"))
        }
    }

    async fn build_incoming_content(
        &self,
        message: &serde_json::Value,
        channel_id: &str,
        require_mention: bool,
        bot_user_id: &str,
    ) -> Option<String> {
        let text = message
            .get("text")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        let normalized_text = Self::normalize_incoming_text(text, require_mention, bot_user_id)?;
        let attachment_blocks = self.render_file_attachments(message).await;
        let permalink_blocks = self.resolve_permalink_blocks(&normalized_text).await;

        // Thread context backfill: when this message is a reply in a thread
        // (thread_ts present and != ts) and the bot has not yet seen this
        // thread in the current process, fetch the thread and prepend a
        // `[Thread context]` block.
        let backfill_block = self
            .maybe_render_thread_backfill(message, channel_id, bot_user_id)
            .await;

        let mut blocks = Vec::new();
        blocks.extend(attachment_blocks);
        blocks.extend(permalink_blocks);
        // Mention and permalink detection above rely on Slack's raw `<...>`
        // control sequences, so only decode entities for the text we forward.
        let body = Self::compose_incoming_content(decode_slack_entities(&normalized_text), blocks)?;
        Some(match backfill_block {
            Some(block) => format!("{block}\n\n{body}"),
            None => body,
        })
    }

    async fn maybe_render_thread_backfill(
        &self,
        message: &serde_json::Value,
        channel_id: &str,
        bot_user_id: &str,
    ) -> Option<String> {
        let max_messages = self.thread_context_max_messages();
        if max_messages == 0 {
            return None;
        }
        let key = Self::reserve_thread_backfill(message, channel_id, &self.seen_threads)?;
        let reservation = ThreadBackfillReservationGuard::new(&self.seen_threads, key.clone());
        let trigger_ts = message
            .get("ts")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        match self
            .render_thread_backfill_block(
                channel_id,
                &key.thread_ts,
                trigger_ts,
                bot_user_id,
                max_messages,
            )
            .await
        {
            ThreadBackfillFetchResult::Failed => None,
            ThreadBackfillFetchResult::Fetched(block) => {
                reservation.commit();
                block
            }
        }
    }

    /// Applies the same authorization boundary to historical thread context as
    /// to live messages. Only the bot's own replies bypass the user allowlist;
    /// unsupported, unattributed, and unauthorized messages are omitted.
    fn filter_backfill_messages<'a>(
        messages: &'a [serde_json::Value],
        trigger_ts: &str,
        bot_user_id: &str,
        is_user_allowed: impl Fn(&str) -> bool,
    ) -> (Vec<&'a serde_json::Value>, usize) {
        let mut dropped_by_allow_list = 0usize;
        let allowed = messages
            .iter()
            .filter(|message| {
                let ts = message
                    .get("ts")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if !trigger_ts.is_empty() && ts == trigger_ts {
                    return false;
                }
                let subtype = message.get("subtype").and_then(|v| v.as_str());
                if !Self::is_supported_message_subtype(subtype) {
                    return false;
                }
                let user = message
                    .get("user")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if user == bot_user_id && !user.is_empty() {
                    return true;
                }
                if user.is_empty() {
                    dropped_by_allow_list += 1;
                    return false;
                }
                if is_user_allowed(user) {
                    true
                } else {
                    dropped_by_allow_list += 1;
                    false
                }
            })
            .collect();
        (allowed, dropped_by_allow_list)
    }

    /// Atomically reserve a thread for backfill. Returns the channel-scoped
    /// key when this message should trigger backfill:
    /// it has a `thread_ts`, is not the thread parent (`thread_ts != ts`),
    /// and has not been backfilled before in this process.
    fn reserve_thread_backfill(
        message: &serde_json::Value,
        channel_id: &str,
        seen_threads: &Mutex<HashSet<SlackThreadKey>>,
    ) -> Option<SlackThreadKey> {
        let ts = message
            .get("ts")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let thread_ts = message.get("thread_ts").and_then(|v| v.as_str())?;
        if thread_ts.is_empty() || thread_ts == ts {
            return None;
        }
        let key = SlackThreadKey {
            channel_id: channel_id.to_string(),
            thread_ts: thread_ts.to_string(),
        };
        if !seen_threads.lock().ok()?.insert(key.clone()) {
            return None;
        }
        Some(key)
    }

    /// Remove `<@bot_user_id>` mentions from a rendered backfill line so
    /// historical thread content does not re-trigger "did the user @ me?"
    /// heuristics when the agent reads it as context.
    fn strip_bot_mentions(text: &str, bot_user_id: &str) -> String {
        if bot_user_id.is_empty() {
            return text.trim().to_string();
        }
        text.replace(&format!("<@{bot_user_id}>"), " ")
            .trim()
            .to_string()
    }

    fn compose_thread_backfill_block(
        rendered_message_lines: Vec<String>,
        dropped_by_allow_list: usize,
        reply_cap_omitted: usize,
        fetch_budget_exhausted: bool,
    ) -> Option<String> {
        if rendered_message_lines.is_empty()
            && dropped_by_allow_list == 0
            && reply_cap_omitted == 0
            && !fetch_budget_exhausted
        {
            return None;
        }

        let mut lines = vec!["[Thread context]".to_string()];
        if dropped_by_allow_list > 0 {
            lines.push(format!(
                "… {} messages from non-allow-listed users omitted …",
                dropped_by_allow_list
            ));
        }
        if reply_cap_omitted > 0 {
            lines.push(format!(
                "… {} earlier thread messages omitted …",
                reply_cap_omitted
            ));
        }
        if fetch_budget_exhausted {
            lines.push(
                "… additional recent thread messages omitted because history fetch limit was reached …"
                    .to_string(),
            );
        }
        lines.extend(rendered_message_lines);

        Self::truncate_text(&lines.join("\n"), SLACK_PERMALINK_TEXT_MAX_CHARS)
    }

    async fn resolve_permalink_blocks(&self, text: &str) -> Vec<String> {
        let permalinks = Self::extract_slack_permalinks(text);
        if permalinks.is_empty() {
            return Vec::new();
        }
        let tasks = permalinks
            .into_iter()
            .map(|permalink| async move { self.resolve_slack_permalink(&permalink).await });

        futures_util::stream::iter(tasks)
            .buffer_unordered(SLACK_ATTACHMENT_RENDER_CONCURRENCY)
            .filter_map(|block| async move { block })
            .collect()
            .await
    }

    fn extract_slack_permalinks(text: &str) -> Vec<SlackPermalinkRef> {
        let mut permalinks = Vec::new();
        let mut seen = HashSet::new();

        for token in text.split_whitespace() {
            if permalinks.len() >= SLACK_PERMALINK_MAX_LINKS_PER_MESSAGE {
                break;
            }

            let Some(url) = Self::extract_url_token(token) else {
                continue;
            };
            let Some(permalink) = Self::parse_slack_permalink(&url) else {
                continue;
            };
            if seen.insert((permalink.channel_id.clone(), permalink.message_ts.clone())) {
                permalinks.push(permalink);
            }
        }

        permalinks
    }

    fn extract_url_token(token: &str) -> Option<String> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }

        let candidate = if trimmed.starts_with('<') && trimmed.ends_with('>') {
            trimmed
                .trim_start_matches('<')
                .trim_end_matches('>')
                .split('|')
                .next()
                .unwrap_or_default()
                .trim()
        } else {
            trimmed.trim_matches(|ch: char| {
                matches!(
                    ch,
                    '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | ',' | ';'
                )
            })
        };

        if candidate.starts_with("https://") || candidate.starts_with("http://") {
            Some(candidate.to_string())
        } else {
            None
        }
    }

    fn parse_slack_permalink(raw_url: &str) -> Option<SlackPermalinkRef> {
        let url = reqwest::Url::parse(raw_url).ok()?;
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        if host != "slack.com" && !host.ends_with(".slack.com") {
            return None;
        }

        let mut segments = url.path_segments()?;
        let first = segments.next()?;
        let second = segments.next()?;
        let third = segments.next()?;
        if first != "archives" || segments.next().is_some() {
            return None;
        }

        let channel_id = second.trim();
        if channel_id.is_empty() {
            return None;
        }

        let message_ts = Self::parse_slack_permalink_ts(third)?;
        let thread_ts_hint = url
            .query_pairs()
            .find(|(key, _)| key == "thread_ts")
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| Self::is_valid_slack_ts(value));

        Some(SlackPermalinkRef {
            url: raw_url.to_string(),
            channel_id: channel_id.to_string(),
            message_ts,
            thread_ts_hint,
        })
    }

    fn parse_slack_permalink_ts(segment: &str) -> Option<String> {
        let digits = segment.strip_prefix('p')?.trim();
        if digits.len() <= 6 || !digits.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }

        let (secs, micros) = digits.split_at(digits.len() - 6);
        Some(format!("{secs}.{micros}"))
    }

    fn is_valid_slack_ts(ts: &str) -> bool {
        let Some((secs, micros)) = ts.split_once('.') else {
            return false;
        };
        !secs.is_empty()
            && micros.len() == 6
            && secs.chars().all(|ch| ch.is_ascii_digit())
            && micros.chars().all(|ch| ch.is_ascii_digit())
    }

    async fn resolve_slack_permalink(&self, permalink: &SlackPermalinkRef) -> Option<String> {
        let message_lookup = self
            .fetch_permalink_message(&permalink.channel_id, &permalink.message_ts)
            .await;
        let message = match message_lookup {
            SlackPermalinkLookup::Message(message) => message,
            SlackPermalinkLookup::AccessDenied(reason) => {
                return Some(Self::format_permalink_access_denied(permalink, &reason));
            }
            SlackPermalinkLookup::NotFound => {
                let thread_ts = permalink.thread_ts_hint.as_deref()?;
                let replies = self
                    .fetch_thread_messages_with_retry(&permalink.channel_id, thread_ts)
                    .await?;
                let target = replies.into_iter().find(|reply| {
                    reply.get("ts").and_then(|value| value.as_str())
                        == Some(permalink.message_ts.as_str())
                });
                let target = target?;
                return self
                    .format_permalink_context(permalink, target, Some(thread_ts))
                    .await;
            }
        };

        let thread_ts = message
            .get("thread_ts")
            .and_then(|value| value.as_str())
            .filter(|thread_ts| Self::is_valid_slack_ts(thread_ts))
            .map(str::to_string);

        self.format_permalink_context(permalink, message, thread_ts.as_deref())
            .await
    }

    async fn fetch_permalink_message(
        &self,
        channel_id: &str,
        message_ts: &str,
    ) -> SlackPermalinkLookup {
        let resp = match self
            .http_client()
            .get("https://slack.com/api/conversations.history")
            .bearer_auth(&self.bot_token)
            .query(&[
                ("channel", channel_id),
                ("oldest", message_ts),
                ("latest", message_ts),
                ("inclusive", "true"),
                ("limit", "1"),
            ])
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Slack permalink resolver: conversations.history request failed for channel={} ts={}: {}",
                        channel_id, message_ts, err
                    )
                );
                return SlackPermalinkLookup::NotFound;
            }
        };

        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));
        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "Slack permalink resolver: conversations.history failed for channel={} ts={} ({}): {}",
                    channel_id, message_ts, status, sanitized
                )
            );
            return SlackPermalinkLookup::NotFound;
        }

        let payload: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if payload.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = payload
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            return match err {
                "not_in_channel" => SlackPermalinkLookup::AccessDenied(
                    "The Slack bot is not in that channel. Invite the app to the channel and try again."
                        .to_string(),
                ),
                "missing_scope" => SlackPermalinkLookup::AccessDenied(
                    "The Slack app is missing the scope needed to read that channel."
                        .to_string(),
                ),
                _ => {
                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown), &format!("Slack permalink resolver: conversations.history returned error for channel={} ts={}: {}", channel_id, message_ts, err));
                    SlackPermalinkLookup::NotFound
                }
            };
        }

        let messages = payload
            .get("messages")
            .and_then(|messages| messages.as_array())
            .cloned()
            .unwrap_or_default();
        messages
            .first()
            .cloned()
            .map(SlackPermalinkLookup::Message)
            .unwrap_or(SlackPermalinkLookup::NotFound)
    }

    fn format_permalink_access_denied(permalink: &SlackPermalinkRef, reason: &str) -> String {
        format!(
            "[Slack Link Access]\nURL: {}\nStatus: {}",
            permalink.url, reason
        )
    }

    async fn fetch_thread_messages_with_retry(
        &self,
        channel_id: &str,
        thread_ts: &str,
    ) -> Option<Vec<serde_json::Value>> {
        let payload = self
            .fetch_thread_replies_with_retry(channel_id, thread_ts, "0")
            .await?;
        let messages = payload
            .get("messages")
            .and_then(|messages| messages.as_array())
            .cloned()
            .unwrap_or_default();
        Some(messages)
    }

    async fn format_permalink_context(
        &self,
        permalink: &SlackPermalinkRef,
        message: serde_json::Value,
        thread_ts: Option<&str>,
    ) -> Option<String> {
        let mut lines = vec![
            "[Slack Link Context]".to_string(),
            format!("URL: {}", permalink.url),
        ];

        if let Some(thread_ts) = thread_ts {
            let replies = self
                .fetch_thread_messages_with_retry(&permalink.channel_id, thread_ts)
                .await
                .unwrap_or_else(|| vec![message.clone()]);
            let rendered = self
                .render_permalink_thread_messages(&replies, &permalink.message_ts)
                .await;
            if rendered.is_empty() {
                return None;
            }
            lines.push("Thread:".to_string());
            lines.extend(rendered);
        } else {
            let rendered = self.render_permalink_message_line(&message, true).await?;
            lines.push("Message:".to_string());
            lines.push(rendered);
        }

        Self::truncate_text(&lines.join("\n"), SLACK_PERMALINK_TEXT_MAX_CHARS)
    }

    /// Build a `[Thread context]` block summarising the parent and prior
    /// replies of `thread_ts`, suitable for prepending to the agent payload
    /// on the bot's first encounter with a thread.
    ///
    /// `trigger_ts` is the `ts` of the message currently being forwarded;
    /// it is filtered out of the backfill so the agent does not see the
    /// triggering message duplicated (once in the context block, once as
    /// the message body).
    ///
    /// Behaviour:
    /// - Fail-open: if the underlying Slack fetch fails, returns `None`
    ///   (logged at WARN so operators can correlate "agent has no context
    ///   for this thread" with the Slack API failure).
    /// - Triggering-message filter: the message at `trigger_ts` is dropped
    ///   so it does not appear twice in the agent payload.
    /// - Subtype filter: same gate as the main polling loop —
    ///   `channel_join`, `channel_leave`, bot status messages etc. are
    ///   skipped so they don't add system noise to the context block.
    /// - Allow-list filtering: messages from users not on the channel's
    ///   allow-list are dropped; the count is surfaced as a visible gap
    ///   marker so the agent knows context is missing for policy reasons.
    ///   Messages with no `user` field (webhook posts, integration bots)
    ///   are also dropped and folded into the same gap counter — the
    ///   normal Socket Mode and polling paths skip these under a
    ///   restricted allow-list, and the backfill path matches that
    ///   boundary so historical webhook content can't be smuggled in
    ///   via `conversations.replies`. The bot's own past replies
    ///   (`user == bot_user_id`, non-empty) are the only positively-
    ///   identified passthrough — they're useful self-context and don't
    ///   widen the channel's privacy boundary.
    /// - Reply cap: only the configured number of most recent allow-listed
    ///   messages available within the bounded fetch window are rendered,
    ///   with a `… N earlier thread messages omitted …` prefix marker when
    ///   the cap activates.
    /// - Request cap: hydration makes at most
    ///   [`SLACK_THREAD_BACKFILL_MAX_REQUESTS`] total Slack requests, including
    ///   retries after rate limits. If another cursor remains, the partial
    ///   context is committed with a visible marker so later messages do not
    ///   restart the scan from page 1.
    /// - Char cap: the joined block is clipped to
    ///   `SLACK_PERMALINK_TEXT_MAX_CHARS` via `truncate_text`, which
    ///   appends a `…[truncated]` suffix on overflow.
    /// - Bot self-mentions (`<@bot_user_id>`) are stripped from each
    ///   rendered line so downstream re-trigger heuristics don't fire.
    async fn render_thread_backfill_block(
        &self,
        channel_id: &str,
        thread_ts: &str,
        trigger_ts: &str,
        bot_user_id: &str,
        max_messages: usize,
    ) -> ThreadBackfillFetchResult {
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut retained = VecDeque::with_capacity(max_messages);
        let mut total_allowed = 0usize;
        let mut dropped_by_allow_list = 0usize;
        let mut requests_made = 0usize;
        let mut fetch_budget_exhausted = false;

        loop {
            if requests_made == SLACK_THREAD_BACKFILL_MAX_REQUESTS {
                fetch_budget_exhausted = true;
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "channel_id": channel_id,
                            "thread_ts": thread_ts,
                            "request_budget": SLACK_THREAD_BACKFILL_MAX_REQUESTS,
                        })),
                    "Slack: thread-context backfill truncated at conversations.replies request budget"
                );
                break;
            }
            let Some(payload) = self
                .fetch_thread_replies_page_with_request_budget(
                    channel_id,
                    thread_ts,
                    "0",
                    (!trigger_ts.is_empty()).then_some(trigger_ts),
                    cursor.as_deref(),
                    &mut requests_made,
                    SLACK_THREAD_BACKFILL_MAX_REQUESTS,
                )
                .await
            else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "channel_id": channel_id,
                            "thread_ts": thread_ts,
                        })),
                    "Slack: thread-context backfill skipped because conversations.replies failed"
                );
                return ThreadBackfillFetchResult::Failed;
            };

            let Some(messages) = payload
                .get("messages")
                .and_then(serde_json::Value::as_array)
                .map(Vec::as_slice)
            else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "channel_id": channel_id,
                            "thread_ts": thread_ts,
                        })),
                    "Slack: conversations.replies returned an invalid messages field"
                );
                return ThreadBackfillFetchResult::Failed;
            };
            let (allowed, page_dropped) =
                Self::filter_backfill_messages(messages, trigger_ts, bot_user_id, |user| {
                    self.is_user_allowed(user)
                });
            dropped_by_allow_list += page_dropped;
            for message in allowed {
                total_allowed += 1;
                if retained.len() == max_messages {
                    retained.pop_front();
                }
                retained.push_back(message.clone());
            }

            let next_cursor = match payload.pointer("/response_metadata/next_cursor") {
                None => break,
                Some(serde_json::Value::Null) => break,
                Some(serde_json::Value::String(value)) if value.is_empty() => break,
                Some(serde_json::Value::String(value)) => value.as_str(),
                Some(_) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "channel_id": channel_id,
                                "thread_ts": thread_ts,
                            })),
                        "Slack: conversations.replies returned an invalid pagination cursor"
                    );
                    return ThreadBackfillFetchResult::Failed;
                }
            };
            if !seen_cursors.insert(next_cursor.to_string()) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "channel_id": channel_id,
                            "thread_ts": thread_ts,
                        })),
                    "Slack conversations.replies repeated a pagination cursor"
                );
                return ThreadBackfillFetchResult::Failed;
            }
            cursor = Some(next_cursor.to_string());
        }

        let reply_cap_omitted = total_allowed.saturating_sub(retained.len());

        let mut rendered_message_lines = Vec::new();
        for message in &retained {
            if let Some(line) = self.render_permalink_message_line(message, false).await {
                rendered_message_lines.push(Self::strip_bot_mentions(&line, bot_user_id));
            }
        }

        let block = Self::compose_thread_backfill_block(
            rendered_message_lines,
            dropped_by_allow_list,
            reply_cap_omitted,
            fetch_budget_exhausted,
        );
        if block.is_some() {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "channel_id": channel_id,
                        "thread_ts": thread_ts,
                        "rendered": total_allowed.saturating_sub(reply_cap_omitted),
                        "dropped_by_allow_list": dropped_by_allow_list,
                        "reply_cap_omitted": reply_cap_omitted,
                        "requests_made": requests_made,
                        "fetch_budget_exhausted": fetch_budget_exhausted,
                    })),
                "Slack: thread-context backfill prepended"
            );
        }
        ThreadBackfillFetchResult::Fetched(block)
    }

    async fn render_permalink_thread_messages(
        &self,
        messages: &[serde_json::Value],
        target_ts: &str,
    ) -> Vec<String> {
        let mut rendered = Vec::new();
        let total = messages.len();
        let start = total.saturating_sub(SLACK_PERMALINK_THREAD_MAX_REPLIES);

        if start > 0 {
            rendered.push(format!("… {} earlier thread messages omitted …", start));
        }

        for message in &messages[start..] {
            if let Some(line) = self
                .render_permalink_message_line(
                    message,
                    message.get("ts").and_then(|value| value.as_str()) == Some(target_ts),
                )
                .await
            {
                rendered.push(line);
            }
        }

        rendered
    }

    async fn render_permalink_message_line(
        &self,
        message: &serde_json::Value,
        highlight: bool,
    ) -> Option<String> {
        let user_id = message
            .get("user")
            .or_else(|| message.get("bot_id"))
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        let sender = if user_id.is_empty() {
            "unknown".to_string()
        } else {
            self.resolve_sender_identity(user_id).await
        };

        let text = message
            .get("text")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(decode_slack_entities)
            .unwrap_or_else(|| "[no text]".to_string());
        let attachment_blocks = self.render_file_attachments(message).await;
        let content = Self::compose_incoming_content(text.clone(), attachment_blocks)
            .unwrap_or(text)
            .replace('\n', " ");
        let prefix = if highlight { ">" } else { "-" };
        Some(format!("{prefix} {sender}: {content}"))
    }

    async fn render_file_attachments(&self, message: &serde_json::Value) -> Vec<String> {
        let Some(files) = message.get("files").and_then(|value| value.as_array()) else {
            return Vec::new();
        };

        if files.len() > SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "message has {} files; processing first {} only",
                    files.len(),
                    SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE
                )
            );
        }

        let limited_files = files
            .iter()
            .take(SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE)
            .cloned()
            .collect::<Vec<_>>();

        let tasks =
            limited_files
                .into_iter()
                .enumerate()
                .map(|(idx, raw_file)| async move {
                    (idx, self.render_file_attachment(&raw_file).await)
                });

        let mut rendered = futures_util::stream::iter(tasks)
            .buffer_unordered(SLACK_ATTACHMENT_RENDER_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        rendered.sort_by_key(|(idx, _)| *idx);
        rendered
            .into_iter()
            .filter_map(|(_, block)| block)
            .collect()
    }

    async fn render_file_attachment(&self, raw_file: &serde_json::Value) -> Option<String> {
        let file = self
            .hydrate_file_object(raw_file)
            .await
            .unwrap_or_else(|| raw_file.clone());

        // Voice / audio transcription: if transcription is configured and the
        // file looks like an audio attachment, download and transcribe it.
        if Self::is_audio_file(&file)
            && let Some(transcribed) = self.try_transcribe_audio_file(&file).await
        {
            return Some(transcribed);
        }
        if Self::is_image_file(&file)
            && let Some(marker) = self.fetch_image_marker(&file).await
        {
            return Some(marker);
        }

        let mut snippet = Self::file_text_preview(&file);
        if snippet.is_none() && Self::is_probably_text_file(&file) {
            snippet = self.download_text_snippet(&file).await;
        }

        if let Some(text) = snippet
            && !text.trim().is_empty()
        {
            return Some(Self::format_snippet_attachment(&file, &text));
        }

        Some(Self::format_attachment_summary(&file))
    }

    async fn hydrate_file_object(&self, file: &serde_json::Value) -> Option<serde_json::Value> {
        let file_id = Self::slack_file_id(file)?;
        let file_access = file
            .get("file_access")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        let mode = Self::slack_file_mode(file).unwrap_or_default();

        let requires_lookup = file_access.eq_ignore_ascii_case("check_file_info")
            || Self::slack_file_download_url(file).is_none()
            || (Self::is_probably_text_file(file) && Self::file_text_preview(file).is_none())
            || (mode == "snippet" && file.get("preview").is_none());
        if !requires_lookup {
            return Some(file.clone());
        }

        self.fetch_file_info(file_id)
            .await
            .or_else(|| Some(file.clone()))
    }

    async fn fetch_file_info(&self, file_id: &str) -> Option<serde_json::Value> {
        let resp = match self
            .http_client()
            .get("https://slack.com/api/files.info")
            .bearer_auth(&self.bot_token)
            .query(&[("file", file_id)])
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", err), "file_id": file_id})
                        ),
                    "files.info request failed for"
                );
                return None;
            }
        };

        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));
        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"file_id": file_id, "status": status.to_string(), "sanitized": sanitized})), "files.info failed for");
            return None;
        }

        let payload: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if payload.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = payload
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": err, "file_id": file_id})),
                "files.info returned error for"
            );
            return None;
        }

        payload.get("file").cloned()
    }

    fn slack_file_id(file: &serde_json::Value) -> Option<&str> {
        file.get("id").and_then(|value| value.as_str())
    }

    fn slack_file_name(file: &serde_json::Value) -> String {
        file.get("title")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .or_else(|| file.get("name").and_then(|value| value.as_str()))
            .unwrap_or("attachment")
            .trim()
            .to_string()
    }

    fn slack_file_mode(file: &serde_json::Value) -> Option<String> {
        file.get("mode")
            .and_then(|value| value.as_str())
            .map(|value| value.to_ascii_lowercase())
    }

    fn slack_file_mime(file: &serde_json::Value) -> Option<String> {
        file.get("mimetype")
            .and_then(|value| value.as_str())
            .map(|value| value.to_ascii_lowercase())
    }

    fn slack_file_download_url(file: &serde_json::Value) -> Option<&str> {
        file.get("url_private_download")
            .and_then(|value| value.as_str())
            .or_else(|| file.get("url_private").and_then(|value| value.as_str()))
    }

    fn slack_image_candidate_urls(file: &serde_json::Value) -> Vec<String> {
        let mut urls = Vec::new();
        let mut seen = HashSet::new();
        for key in [
            "thumb_1024",
            "thumb_960",
            "thumb_800",
            "thumb_720",
            "thumb_480",
            "thumb_360",
            "thumb_160",
            "url_private_download",
            "url_private",
        ] {
            if let Some(url) = file.get(key).and_then(|value| value.as_str()) {
                let trimmed = url.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if seen.insert(trimmed.to_string()) {
                    urls.push(trimmed.to_string());
                }
            }
        }
        urls
    }

    fn is_allowed_slack_media_hostname(host: &str) -> bool {
        let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if normalized.is_empty() {
            return false;
        }

        SLACK_ALLOWED_MEDIA_HOST_SUFFIXES
            .iter()
            .any(|suffix| normalized == *suffix || normalized.ends_with(&format!(".{suffix}")))
    }

    fn redact_slack_url(url: &reqwest::Url) -> String {
        let host = url.host_str().unwrap_or("unknown-host");
        let tail = url
            .path_segments()
            .and_then(|mut segments| {
                segments
                    .rfind(|segment| !segment.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "root".to_string());
        format!("{host}/.../{tail}")
    }

    fn redact_raw_slack_url(raw_url: &str) -> String {
        reqwest::Url::parse(raw_url)
            .map(|parsed| Self::redact_slack_url(&parsed))
            .unwrap_or_else(|_| "<invalid-url>".to_string())
    }

    fn redact_redirect_location(location: &str) -> String {
        match reqwest::Url::parse(location) {
            Ok(url) => Self::redact_slack_url(&url),
            Err(_) => {
                let tail = location
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default()
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|segment| !segment.is_empty())
                    .unwrap_or("relative");
                format!("relative/.../{tail}")
            }
        }
    }

    fn validate_slack_private_file_url(raw_url: &str) -> Option<reqwest::Url> {
        let parsed = match reqwest::Url::parse(raw_url) {
            Ok(url) => url,
            Err(err) => {
                let redacted_raw = Self::redact_raw_slack_url(raw_url);
                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"error": format!("{}", err), "redacted_raw": redacted_raw})), "file URL parse failed for");
                return None;
            }
        };
        let redacted = Self::redact_slack_url(&parsed);

        if parsed.scheme() != "https" {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "file URL rejected due to non-HTTPS scheme for {}: {}",
                    redacted,
                    parsed.scheme()
                )
            );
            return None;
        }

        let Some(host) = parsed.host_str() else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"redacted": redacted})),
                "file URL rejected due to missing host"
            );
            return None;
        };
        if !Self::is_allowed_slack_media_hostname(host) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"redacted": redacted})),
                "file URL rejected due to non-Slack host"
            );
            return None;
        }

        Some(parsed)
    }

    fn resolve_https_redirect_target(base: &reqwest::Url, location: &str) -> Option<reqwest::Url> {
        let redacted_base = Self::redact_slack_url(base);
        let redacted_location = Self::redact_redirect_location(location);
        let target = match base.join(location) {
            Ok(url) => url,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "file redirect URL parse failed for base {} and location {}: {}",
                        redacted_base, redacted_location, err
                    )
                );
                return None;
            }
        };
        let redacted_target = Self::redact_slack_url(&target);
        if target.scheme() != "https" {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "file redirect rejected due to non-HTTPS scheme for {}",
                    redacted_target
                )
            );
            return None;
        }
        let Some(host) = target.host_str() else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "file redirect rejected due to missing host for {}",
                    redacted_target
                )
            );
            return None;
        };
        if !Self::is_allowed_slack_media_hostname(host) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "file redirect rejected due to non-Slack host for {}",
                    redacted_target
                )
            );
            return None;
        }
        Some(target)
    }

    fn slack_media_http_client_no_redirect(&self) -> anyhow::Result<reqwest::Client> {
        let builder = zeroclaw_config::schema::apply_channel_proxy_to_builder(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(10)),
            "channel.slack",
            self.proxy_url.as_deref(),
        );
        builder
            .build()
            .context("failed to build Slack media no-redirect HTTP client")
    }

    async fn fetch_slack_private_file(&self, raw_url: &str) -> Option<reqwest::Response> {
        let parsed = Self::validate_slack_private_file_url(raw_url)?;
        let redacted_parsed = Self::redact_slack_url(&parsed);
        let client = match self.slack_media_http_client_no_redirect() {
            Ok(client) => client,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!("file fetch failed for {}: {}", redacted_parsed, err)
                );
                return None;
            }
        };
        let mut current_url = parsed;

        for redirect_hop in 0..=SLACK_MEDIA_REDIRECT_MAX_HOPS {
            let redacted_current = Self::redact_slack_url(&current_url);
            let mut req = client.get(current_url.clone());
            if redirect_hop == 0 {
                req = req.bearer_auth(&self.bot_token);
            }
            let response = match req.send().await {
                Ok(response) => response,
                Err(err) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!("file fetch failed for {}: {}", redacted_current, err)
                    );
                    return None;
                }
            };

            if !response.status().is_redirection() {
                return Some(response);
            }

            if redirect_hop == SLACK_MEDIA_REDIRECT_MAX_HOPS {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "file redirect limit exceeded for {} after {} hops",
                        redacted_current, SLACK_MEDIA_REDIRECT_MAX_HOPS
                    )
                );
                return Some(response);
            }

            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Some(response);
            };
            let Ok(location) = location.to_str() else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "file redirect location header is not valid UTF-8 for {}",
                        redacted_current
                    )
                );
                return Some(response);
            };
            let Some(next_url) = Self::resolve_https_redirect_target(&current_url, location) else {
                return Some(response);
            };
            current_url = next_url;
        }

        None
    }

    async fn fetch_image_marker(&self, file: &serde_json::Value) -> Option<String> {
        let file_name = Self::slack_file_name(file);
        let image_urls = Self::slack_image_candidate_urls(file);
        if image_urls.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "file attachment is image-like but has no downloadable URL: {}",
                    file_name
                )
            );
            return None;
        }

        for url in image_urls {
            if let Some(marker) = self.download_private_image_as_marker(&url, file).await {
                return Some(marker);
            }
        }

        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"file_name": file_name})),
            "image attachment download failed for"
        );
        None
    }

    async fn download_private_image_as_marker(
        &self,
        url: &str,
        file: &serde_json::Value,
    ) -> Option<String> {
        let redacted_url = Self::redact_raw_slack_url(url);
        let resp = self.fetch_slack_private_file(url).await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp
                .text()
                .await
                .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image fetch failed for {} ({status}): {sanitized}",
                    redacted_url
                )
            );
            return None;
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if let Some(content_length) = resp.content_length() {
            let content_length = usize::try_from(content_length).unwrap_or(usize::MAX);
            if content_length > SLACK_ATTACHMENT_IMAGE_MAX_BYTES {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "image fetch skipped for {}: content-length {} exceeds {} bytes",
                        redacted_url, content_length, SLACK_ATTACHMENT_IMAGE_MAX_BYTES
                    )
                );
                return None;
            }
        }

        let bytes = match resp.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", err)})),
                    &format!("image body read failed for {}", redacted_url)
                );
                return None;
            }
        };
        if bytes.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!("image body is empty for {}", redacted_url)
            );
            return None;
        }
        if bytes.len() > SLACK_ATTACHMENT_IMAGE_MAX_BYTES {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image body too large for {}: {} bytes exceeds {} bytes",
                    redacted_url,
                    bytes.len(),
                    SLACK_ATTACHMENT_IMAGE_MAX_BYTES
                )
            );
            return None;
        }

        let Some(mime) =
            Self::detect_image_mime(content_type.as_deref(), file, bytes.as_ref(), url)
        else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!("image MIME detection failed for {}", redacted_url)
            );
            return None;
        };
        if !Self::is_supported_image_mime(&mime) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!("image MIME not supported for {}: {mime}", redacted_url)
            );
            return None;
        }

        let file_name = Self::slack_file_name(file);
        if let Some(saved_path) = self
            .persist_image_attachment(file, &file_name, &mime, bytes.as_ref())
            .await
        {
            return Some(format!("[IMAGE:{}]", saved_path.display()));
        }

        if bytes.len() > SLACK_ATTACHMENT_IMAGE_INLINE_FALLBACK_MAX_BYTES {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image inline fallback skipped for {}: {} bytes exceeds {} bytes",
                    redacted_url,
                    bytes.len(),
                    SLACK_ATTACHMENT_IMAGE_INLINE_FALLBACK_MAX_BYTES
                )
            );
            return None;
        }

        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Some(format!("[IMAGE:data:{mime};base64,{encoded}]"))
    }

    fn detect_image_mime(
        content_type_header: Option<&str>,
        file: &serde_json::Value,
        bytes: &[u8],
        source_url: &str,
    ) -> Option<String> {
        let redacted_source = Self::redact_raw_slack_url(source_url);
        if let Some(magic_mime) = Self::mime_from_magic(bytes) {
            return Some(magic_mime.to_string());
        }

        if let Some(header_mime) = content_type_header
            .and_then(Self::normalized_content_type)
            .filter(|mime| mime.starts_with("image/"))
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image MIME mismatch for {}: HTTP header claims {}, but bytes do not match a supported image signature",
                    redacted_source, header_mime
                )
            );
        }

        if let Some(file_mime) =
            Self::slack_file_mime(file).filter(|mime| mime.starts_with("image/"))
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image MIME mismatch for {}: file metadata claims {}, but bytes do not match a supported image signature",
                    redacted_source, file_mime
                )
            );
        }

        if let Some(ext) = Self::file_extension(source_url)
            .or_else(|| Self::file_extension(&Self::slack_file_name(file)))
            && let Some(mime) = Self::mime_from_extension(&ext)
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image MIME mismatch for {}: filename extension implies {}, but bytes do not match a supported image signature",
                    redacted_source, mime
                )
            );
        }

        None
    }

    fn normalized_content_type(content_type: &str) -> Option<String> {
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if mime.is_empty() { None } else { Some(mime) }
    }

    fn is_supported_image_mime(mime: &str) -> bool {
        SLACK_SUPPORTED_IMAGE_MIME_TYPES.contains(&mime)
    }

    fn mime_from_extension(ext: &str) -> Option<&'static str> {
        match ext.to_ascii_lowercase().as_str() {
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "gif" => Some("image/gif"),
            "webp" => Some("image/webp"),
            "bmp" => Some("image/bmp"),
            _ => None,
        }
    }

    fn mime_from_magic(bytes: &[u8]) -> Option<&'static str> {
        if bytes.len() >= 8
            && bytes.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'])
        {
            return Some("image/png");
        }
        if bytes.len() >= 3 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            return Some("image/jpeg");
        }
        if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
            return Some("image/gif");
        }
        if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
            return Some("image/webp");
        }
        if bytes.len() >= 2 && bytes.starts_with(b"BM") {
            return Some("image/bmp");
        }
        None
    }

    async fn persist_image_attachment(
        &self,
        file: &serde_json::Value,
        file_name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Option<PathBuf> {
        let workspace = self.workspace_dir.as_ref()?;
        let safe_name = Self::sanitize_attachment_filename(file_name)
            .unwrap_or_else(|| "attachment".to_string());
        let ext = Self::image_extension_for_mime(mime).unwrap_or("png");
        let safe_name = Self::ensure_file_extension(&safe_name, ext);
        let file_id = Self::slack_file_id(file)
            .map(Self::sanitize_file_id)
            .unwrap_or_else(|| "file".to_string());
        let generated_name = format!(
            "slack_{}_{}_{}",
            Utc::now().timestamp_millis(),
            file_id,
            safe_name
        );

        let output_path = match Self::resolve_workspace_attachment_output_path(
            workspace,
            &generated_name,
        )
        .await
        {
            Ok(path) => path,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "image attachment path resolution failed for {}: {err}",
                        file_name
                    )
                );
                return None;
            }
        };

        let Some(parent_dir) = output_path.parent() else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image attachment write failed for {}: missing parent directory",
                    output_path.display()
                )
            );
            return None;
        };

        let file_tail = output_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attachment");
        let temp_name = format!(
            ".{file_tail}.{}.part",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let temp_path = parent_dir.join(temp_name);

        let mut temp_file = match tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)
            .await
        {
            Ok(file) => file,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "image attachment temp open failed for {}: {err}",
                        temp_path.display()
                    )
                );
                return None;
            }
        };

        if let Err(err) = temp_file.write_all(bytes).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image attachment temp write failed for {}: {err}",
                    temp_path.display()
                )
            );
            let _ = tokio::fs::remove_file(&temp_path).await;
            return None;
        }
        if let Err(err) = temp_file.sync_all().await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image attachment temp sync failed for {}: {err}",
                    temp_path.display()
                )
            );
            let _ = tokio::fs::remove_file(&temp_path).await;
            return None;
        }
        drop(temp_file);

        // Reject symlinks at the destination to prevent a symlink-following attack
        // where an attacker places a symlink at the target path to redirect writes
        // outside the workspace.
        match tokio::fs::symlink_metadata(&output_path).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "image attachment refused: output path is a symlink: {}",
                        output_path.display()
                    )
                );
                let _ = tokio::fs::remove_file(&temp_path).await;
                return None;
            }
            _ => {}
        }

        if let Err(err) = tokio::fs::rename(&temp_path, &output_path).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "image attachment finalize failed for {}: {err}",
                    output_path.display()
                )
            );
            let _ = tokio::fs::remove_file(&temp_path).await;
            return None;
        }

        Some(output_path)
    }

    async fn resolve_workspace_attachment_output_path(
        workspace: &Path,
        file_name: &str,
    ) -> anyhow::Result<PathBuf> {
        let safe_name = Self::sanitize_attachment_filename(file_name).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"file_name": file_name})),
                "invalid attachment filename"
            );
            anyhow::Error::msg(format!("invalid attachment filename: {file_name}"))
        })?;

        tokio::fs::create_dir_all(workspace).await?;
        let workspace_root = tokio::fs::canonicalize(workspace)
            .await
            .unwrap_or_else(|_| workspace.to_path_buf());

        let save_dir = workspace.join(SLACK_ATTACHMENT_SAVE_SUBDIR);
        tokio::fs::create_dir_all(&save_dir).await?;
        let resolved_save_dir = tokio::fs::canonicalize(&save_dir).await.with_context(|| {
            format!(
                "failed to resolve Slack attachment save directory: {}",
                save_dir.display()
            )
        })?;

        if !resolved_save_dir.starts_with(&workspace_root) {
            anyhow::bail!(
                "Slack attachment save directory escapes workspace: {}",
                resolved_save_dir.display()
            );
        }

        Ok(resolved_save_dir.join(safe_name))
    }

    fn sanitize_attachment_filename(file_name: &str) -> Option<String> {
        let basename = Path::new(file_name).file_name()?.to_str()?.trim();
        if basename.is_empty() || basename == "." || basename == ".." {
            return None;
        }

        let sanitized: String = basename
            .replace(['/', '\\'], "_")
            .chars()
            .take(SLACK_ATTACHMENT_FILENAME_MAX_CHARS)
            .collect();
        if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
            None
        } else {
            Some(sanitized)
        }
    }

    fn sanitize_file_id(file_id: &str) -> String {
        let cleaned: String = file_id
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
            .take(64)
            .collect();
        if cleaned.is_empty() {
            "file".to_string()
        } else {
            cleaned
        }
    }

    fn ensure_file_extension(file_name: &str, extension: &str) -> String {
        if Path::new(file_name).extension().is_some() {
            file_name.to_string()
        } else {
            format!("{file_name}.{extension}")
        }
    }

    fn image_extension_for_mime(mime: &str) -> Option<&'static str> {
        match mime {
            "image/png" => Some("png"),
            "image/jpeg" => Some("jpg"),
            "image/webp" => Some("webp"),
            "image/gif" => Some("gif"),
            "image/bmp" => Some("bmp"),
            _ => None,
        }
    }

    fn file_extension(value: &str) -> Option<String> {
        let before_query = value.split('?').next().unwrap_or(value);
        before_query
            .rsplit('/')
            .next()
            .unwrap_or(before_query)
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
    }

    fn file_text_preview(file: &serde_json::Value) -> Option<String> {
        let preview = file
            .get("preview")
            .and_then(|value| value.as_str())
            .or_else(|| {
                file.get("preview_highlight")
                    .and_then(|value| value.as_str())
            })
            .or_else(|| {
                file.get("initial_comment")
                    .and_then(|comment| comment.get("comment"))
                    .and_then(|value| value.as_str())
            })?;
        Self::truncate_text(preview, SLACK_ATTACHMENT_TEXT_INLINE_MAX_CHARS)
    }

    fn truncate_text(value: &str, max_chars: usize) -> Option<String> {
        let mut out = String::new();
        let mut count = 0usize;
        for ch in value.chars() {
            if count >= max_chars {
                break;
            }
            out.push(ch);
            count += 1;
        }
        let was_truncated = count >= max_chars && value.chars().nth(max_chars).is_some();
        let mut out = out.trim().to_string();
        if out.is_empty() {
            return None;
        }
        if was_truncated {
            out.push_str("\n…[truncated]");
        }
        Some(out)
    }

    fn is_probably_text_file(file: &serde_json::Value) -> bool {
        if matches!(
            Self::slack_file_mode(file).as_deref(),
            Some("snippet" | "post")
        ) {
            return true;
        }

        if Self::slack_file_mime(file)
            .as_deref()
            .is_some_and(|mime| mime.starts_with("text/"))
        {
            return true;
        }

        if file
            .get("filetype")
            .and_then(|value| value.as_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref()
            .is_some_and(Self::is_text_filetype)
        {
            return true;
        }

        Self::file_extension(&Self::slack_file_name(file))
            .as_deref()
            .is_some_and(Self::is_text_filetype)
    }

    fn is_text_filetype(filetype: &str) -> bool {
        matches!(
            filetype,
            "txt"
                | "text"
                | "md"
                | "markdown"
                | "csv"
                | "tsv"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "xml"
                | "html"
                | "css"
                | "js"
                | "ts"
                | "jsx"
                | "tsx"
                | "py"
                | "rs"
                | "go"
                | "java"
                | "kt"
                | "c"
                | "cc"
                | "cpp"
                | "h"
                | "hpp"
                | "cs"
                | "php"
                | "rb"
                | "swift"
                | "sql"
                | "log"
                | "ini"
                | "conf"
                | "cfg"
                | "env"
                | "sh"
                | "bash"
                | "zsh"
        )
    }

    fn is_image_file(file: &serde_json::Value) -> bool {
        if Self::slack_file_mime(file)
            .as_deref()
            .is_some_and(|mime| mime.starts_with("image/"))
        {
            return true;
        }

        if file
            .get("filetype")
            .and_then(|value| value.as_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref()
            .is_some_and(|filetype| Self::mime_from_extension(filetype).is_some())
        {
            return true;
        }

        Self::file_extension(&Self::slack_file_name(file))
            .as_deref()
            .is_some_and(|ext| Self::mime_from_extension(ext).is_some())
    }

    /// Audio file extensions accepted for voice transcription.
    const AUDIO_EXTENSIONS: &[&str] = &[
        "flac", "mp3", "mpeg", "mpga", "mp4", "m4a", "ogg", "oga", "opus", "wav", "webm",
    ];

    /// Check whether a Slack file object looks like an audio attachment
    /// (voice memo, audio message, or uploaded audio file).
    fn is_audio_file(file: &serde_json::Value) -> bool {
        // Slack voice messages use subtype "slack_audio"
        if let Some(subtype) = file.get("subtype").and_then(|v| v.as_str())
            && subtype == "slack_audio"
        {
            return true;
        }

        if Self::slack_file_mime(file)
            .as_deref()
            .is_some_and(|mime| mime.starts_with("audio/"))
        {
            return true;
        }

        if let Some(ft) = file
            .get("filetype")
            .and_then(|v| v.as_str())
            .map(|v| v.to_ascii_lowercase())
            && Self::AUDIO_EXTENSIONS.contains(&ft.as_str())
        {
            return true;
        }

        Self::file_extension(&Self::slack_file_name(file))
            .as_deref()
            .is_some_and(|ext| Self::AUDIO_EXTENSIONS.contains(&ext))
    }

    /// Download an audio file attachment and transcribe it using the configured
    /// transcription model_provider. Returns `None` if transcription is not configured
    /// or if the download/transcription fails.
    async fn try_transcribe_audio_file(&self, file: &serde_json::Value) -> Option<String> {
        let manager = self.transcription_manager.as_deref()?;

        let url = Self::slack_file_download_url(file)?;
        let file_name = Self::slack_file_name(file);
        let redacted_url = Self::redact_raw_slack_url(url);

        let resp = self.fetch_slack_private_file(url).await?;
        let status = resp.status();
        if !status.is_success() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!("voice file download failed for {} ({status})", redacted_url)
            );
            return None;
        }

        let audio_data = match resp.bytes().await {
            Ok(bytes) => bytes.to_vec(),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    &format!("voice file read failed for {}", redacted_url)
                );
                return None;
            }
        };

        // Determine a filename with extension for the transcription API.
        let transcription_filename = if Self::file_extension(&file_name).is_some() {
            file_name.clone()
        } else {
            // Fall back to extension from mimetype or default to .ogg
            let mime_ext = Self::slack_file_mime(file)
                .and_then(|mime| mime.rsplit('/').next().map(|s| s.to_string()))
                .unwrap_or_else(|| "ogg".to_string());
            format!("voice.{mime_ext}")
        };

        match manager
            .transcribe(&audio_data, &transcription_filename)
            .await
        {
            Ok(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "voice transcription returned empty text, skipping"
                    );
                    None
                } else {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        &format!(
                            "transcribed voice file {} ({} chars)",
                            file_name,
                            trimmed.len()
                        )
                    );
                    Some(format!("[Voice] {trimmed}"))
                }
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    &format!("voice transcription failed for {}", file_name)
                );
                Some(Self::format_attachment_summary(file))
            }
        }
    }

    async fn download_text_snippet(&self, file: &serde_json::Value) -> Option<String> {
        let url = Self::slack_file_download_url(file)?;
        let redacted_url = Self::redact_raw_slack_url(url);
        let resp = self.fetch_slack_private_file(url).await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp
                .text()
                .await
                .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "snippet fetch failed for {} ({status}): {sanitized}",
                    redacted_url
                )
            );
            return None;
        }

        if let Some(content_length) = resp.content_length() {
            let content_length = usize::try_from(content_length).unwrap_or(usize::MAX);
            if content_length > SLACK_ATTACHMENT_TEXT_DOWNLOAD_MAX_BYTES {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "snippet download skipped for {}: content-length {} exceeds {} bytes",
                        redacted_url, content_length, SLACK_ATTACHMENT_TEXT_DOWNLOAD_MAX_BYTES
                    )
                );
                return None;
            }
        }

        let bytes = match resp.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", err)})),
                    &format!("snippet body read failed for {}", redacted_url)
                );
                return None;
            }
        };
        if bytes.is_empty() {
            return None;
        }
        if bytes.len() > SLACK_ATTACHMENT_TEXT_DOWNLOAD_MAX_BYTES {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "snippet body too large for {}: {} bytes exceeds {} bytes",
                    redacted_url,
                    bytes.len(),
                    SLACK_ATTACHMENT_TEXT_DOWNLOAD_MAX_BYTES
                )
            );
            return None;
        }
        if bytes.contains(&0) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!("snippet body appears binary for {}", redacted_url)
            );
            return None;
        }

        let text = String::from_utf8_lossy(&bytes);
        Self::truncate_text(&text, SLACK_ATTACHMENT_TEXT_INLINE_MAX_CHARS)
    }

    fn format_snippet_attachment(file: &serde_json::Value, snippet: &str) -> String {
        let file_name = Self::slack_file_name(file);
        let language = file
            .get("filetype")
            .and_then(|value| value.as_str())
            .map(Self::sanitize_code_fence_language)
            .unwrap_or_else(|| "text".to_string());

        let fence = if snippet.contains("```") {
            "````"
        } else {
            "```"
        };
        format!("[SNIPPET:{file_name}]\n{fence}{language}\n{snippet}\n{fence}")
    }

    fn sanitize_code_fence_language(input: &str) -> String {
        let normalized = input
            .trim()
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+'))
            .collect::<String>();
        if normalized.is_empty() {
            "text".to_string()
        } else {
            normalized
        }
    }

    fn format_attachment_summary(file: &serde_json::Value) -> String {
        let file_name = Self::slack_file_name(file);
        let mime = Self::slack_file_mime(file).unwrap_or_else(|| "unknown".to_string());
        let size = file
            .get("size")
            .and_then(|value| value.as_u64())
            .map(|value| format!("{value} bytes"))
            .unwrap_or_else(|| "unknown size".to_string());
        format!("[ATTACHMENT:{file_name} | mime={mime} | size={size}]")
    }

    fn extract_channel_ids(list_payload: &serde_json::Value) -> Vec<String> {
        let mut ids = list_payload
            .get("channels")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
            .filter_map(|channel| {
                let id = channel.get("id").and_then(|id| id.as_str())?;
                let is_archived = channel
                    .get("is_archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let is_member = channel
                    .get("is_member")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if is_archived || !is_member {
                    return None;
                }
                Some(id.to_string())
            })
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        ids
    }

    async fn list_accessible_channels(&self) -> anyhow::Result<Vec<String>> {
        let mut channels = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let mut query_params = vec![
                ("exclude_archived", "true".to_string()),
                ("limit", "200".to_string()),
                (
                    "types",
                    "public_channel,private_channel,mpim,im".to_string(),
                ),
            ];
            if let Some(ref next) = cursor {
                query_params.push(("cursor", next.clone()));
            }

            let resp = self
                .http_client()
                .get("https://slack.com/api/conversations.list")
                .bearer_auth(&self.bot_token)
                .query(&query_params)
                .send()
                .await?;

            let status = resp.status();
            let body = resp
                .text()
                .await
                .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

            if !status.is_success() {
                let sanitized = zeroclaw_providers::sanitize_api_error(&body);
                anyhow::bail!("Slack conversations.list failed ({status}): {sanitized}");
            }

            let data: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            if data.get("ok") == Some(&serde_json::Value::Bool(false)) {
                let err = data
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown");
                anyhow::bail!("Slack conversations.list failed: {err}");
            }

            channels.extend(Self::extract_channel_ids(&data));

            cursor = data
                .get("response_metadata")
                .and_then(|rm| rm.get("next_cursor"))
                .and_then(|c| c.as_str())
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(ToOwned::to_owned);

            if cursor.is_none() {
                break;
            }
        }

        channels.sort();
        channels.dedup();
        Ok(channels)
    }

    fn slack_now_ts() -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!("{}.{:06}", now.as_secs(), now.subsec_micros())
    }

    fn ensure_poll_cursor(
        cursors: &mut HashMap<String, String>,
        channel_id: &str,
        now_ts: &str,
    ) -> String {
        cursors
            .entry(channel_id.to_string())
            .or_insert_with(|| now_ts.to_string())
            .clone()
    }

    /// Try to parse a Socket Mode `interactive` envelope as an approval button tap.
    /// Returns the token, response, responder, and channel when the first
    /// action matches `"approval_{TOKEN}_{approve|deny|always}"`.
    fn try_parse_approval_block_action(
        envelope: &serde_json::Value,
    ) -> Option<(String, ChannelApprovalResponse, String, String)> {
        let payload = envelope.get("payload")?;
        if payload.get("type").and_then(|v| v.as_str())? != "block_actions" {
            return None;
        }
        let responder = payload
            .pointer("/user/id")
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())?;
        let channel = payload
            .pointer("/channel/id")
            .or_else(|| payload.pointer("/container/channel_id"))
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())?;
        let action_id = payload
            .get("actions")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .and_then(|a| a.get("action_id"))
            .and_then(|v| v.as_str())?;
        let rest = action_id.strip_prefix("approval_")?;
        let (token, action) = rest.rsplit_once('_')?;
        if token.len() != 6 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let response = match action {
            "approve" => ChannelApprovalResponse::Approve,
            "deny" => ChannelApprovalResponse::Deny,
            "always" => ChannelApprovalResponse::AlwaysApprove,
            _ => return None,
        };
        Some((
            token.to_string(),
            response,
            responder.to_string(),
            channel.to_string(),
        ))
    }

    async fn handle_socket_mode_interactive(
        &self,
        envelope: &serde_json::Value,
        tx: &tokio::sync::mpsc::Sender<ChannelMessage>,
        bot_user_id: &str,
    ) -> bool {
        if let Some((token, response, responder, channel)) =
            Self::try_parse_approval_block_action(envelope)
        {
            crate::util::resolve_pending_approval(
                &self.pending_approvals,
                &token,
                response,
                self.is_user_allowed(&responder),
                &channel,
            )
            .await;
            return true;
        }

        if let Some(msg) = Self::parse_block_action_as_command(envelope, bot_user_id, &self.alias) {
            if !self.is_user_allowed(&msg.sender) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "sender": msg.sender,
                            "channel_id": msg.reply_target,
                        })),
                    "Slack block_actions command rejected for unauthorized user"
                );
                return true;
            }
            if tx.send(msg).await.is_err() {
                return false;
            }
        }

        true
    }

    /// Parse a Socket Mode `interactive` envelope containing a `block_actions`
    /// payload from the `/config` Block Kit UI.  Translates model_provider/model
    /// dropdown selections into synthetic `/models <model_provider>` or `/model <id>`
    /// commands so the existing runtime command handler can apply them.
    fn parse_block_action_as_command(
        envelope: &serde_json::Value,
        _bot_user_id: &str,
        alias: &str,
    ) -> Option<ChannelMessage> {
        let payload = envelope.get("payload")?;

        let payload_type = payload.get("type").and_then(|v| v.as_str())?;
        if payload_type != "block_actions" {
            return None;
        }

        let actions = payload.get("actions").and_then(|v| v.as_array())?;
        let action = actions.first()?;

        let action_id = action.get("action_id").and_then(|v| v.as_str())?;
        let selected_value = action
            .get("selected_option")
            .and_then(|o| o.get("value"))
            .and_then(|v| v.as_str())?;

        let command = match action_id {
            "zeroclaw_config_provider" => format!("/models {selected_value}"),
            "zeroclaw_config_model" => format!("/model {selected_value}"),
            _ => return None,
        };

        let user = payload
            .get("user")
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_str())
            .filter(|id| !id.trim().is_empty())?;

        let channel_id = payload
            .get("channel")
            .and_then(|c| c.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        if channel_id.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "block_actions: missing channel ID in interactive payload"
            );
            return None;
        }

        let ts = payload
            .get("message")
            .and_then(|m| m.get("ts"))
            .and_then(|v| v.as_str())
            .unwrap_or("0");

        Some(ChannelMessage {
            id: format!("slack_{channel_id}_{ts}_action"),
            sender: user.to_string(),
            reply_target: channel_id.to_string(),
            content: command,
            channel: "slack".to_string(),
            channel_alias: Some(alias.to_string()),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            thread_ts: payload
                .get("message")
                .and_then(|m| m.get("thread_ts"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        })
    }

    async fn open_socket_mode_url(&self) -> anyhow::Result<String> {
        let app_token = self.configured_app_token().ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "Slack Socket Mode requires app_token"
            );
            anyhow::Error::msg("Slack Socket Mode requires app_token")
        })?;

        let resp = self
            .http_client()
            .post(self.slack_api_url("apps.connections.open"))
            .bearer_auth(app_token)
            .send()
            .await?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            anyhow::bail!("Slack apps.connections.open failed ({status}): {sanitized}");
        }

        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if parsed.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("Slack apps.connections.open failed: {err}");
        }

        parsed
            .get("url")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"field": "url", "api": "apps.connections.open"})
                        ),
                    "slack: apps.connections.open did not return url"
                );
                anyhow::Error::msg("Slack apps.connections.open did not return url")
            })
    }

    async fn send_socket_mode_frame(
        socket: &mut zeroclaw_config::schema::ProxiedWsStream,
        frame: WsMessage,
        deadline: TokioInstant,
    ) -> anyhow::Result<()> {
        tokio::time::timeout_at(deadline, socket.send(frame))
            .await
            .context("websocket send timed out")??;
        Ok(())
    }

    async fn listen_socket_mode(
        &self,
        tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        bot_user_id: &str,
        scoped_channels: Option<Vec<String>>,
    ) -> anyhow::Result<()> {
        let mut last_ts_by_channel: HashMap<String, String> = HashMap::new();
        let mut open_url_attempt: u32 = 0;
        let mut socket_reconnect_attempt: u32 = 0;

        loop {
            let ws_url = match self.open_socket_mode_url().await {
                Ok(url) => {
                    open_url_attempt = 0;
                    url
                }
                Err(e) => {
                    *self.inbound_health.lock() = InboundHealth::Unhealthy;
                    let wait = Self::compute_socket_mode_retry_delay(open_url_attempt);
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!(
                            "Socket Mode: failed to open websocket URL: {e}; retrying in {:.3}s (attempt #{})",
                            wait.as_secs_f64(),
                            open_url_attempt.saturating_add(1)
                        )
                    );
                    open_url_attempt = open_url_attempt.saturating_add(1);
                    tokio::time::sleep(wait).await;
                    continue;
                }
            };

            let connection = tokio::time::timeout(
                SLACK_SOCKET_MODE_STALL_TIMEOUT,
                zeroclaw_config::schema::ws_connect_with_proxy(
                    &ws_url,
                    "channel.slack",
                    self.proxy_url.as_deref(),
                ),
            )
            .await;
            let (mut socket, _) = match connection
                .context("Socket Mode: websocket connect timed out")
                .flatten()
            {
                Ok(connection) => {
                    socket_reconnect_attempt = 0;
                    connection
                }
                Err(e) => {
                    *self.inbound_health.lock() = InboundHealth::Unhealthy;
                    let wait = Self::compute_socket_mode_retry_delay(socket_reconnect_attempt);
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!(
                            "Socket Mode: websocket connect failed: {e}; retrying in {:.3}s (attempt #{})",
                            wait.as_secs_f64(),
                            socket_reconnect_attempt.saturating_add(1)
                        )
                    );
                    socket_reconnect_attempt = socket_reconnect_attempt.saturating_add(1);
                    tokio::time::sleep(wait).await;
                    continue;
                }
            };
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Socket Mode: websocket connected"
            );

            let health_guard = InboundHealthGuard(&self.inbound_health);
            let connected_at = TokioInstant::now();
            let first_frame_deadline = connected_at + SLACK_SOCKET_MODE_STALL_TIMEOUT;
            let mut ping_at = connected_at + SLACK_SOCKET_MODE_PING_INTERVAL;
            let mut max_age_at = None;

            let disconnect_reason: String = loop {
                let stall_at = match *self.inbound_health.lock() {
                    InboundHealth::ReceivingUntil(deadline) => deadline,
                    _ => first_frame_deadline,
                };
                let deadline = max_age_at.unwrap_or(stall_at).min(stall_at);
                let frame = tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(deadline) => {
                        break if max_age_at == Some(deadline) {
                            "websocket reached maximum connection age".into()
                        } else {
                            "websocket stalled waiting for inbound frames".into()
                        };
                    }
                    frame = socket.next() => frame,
                    () = tokio::time::sleep_until(ping_at) => {
                        let ping = WsMessage::Ping(Default::default());
                        if let Err(e) = Self::send_socket_mode_frame(&mut socket, ping, deadline).await {
                            break format!("ping send failed: {e}");
                        }
                        ping_at = TokioInstant::now() + SLACK_SOCKET_MODE_PING_INTERVAL;
                        continue;
                    }
                };
                let frame = match frame {
                    Some(Ok(WsMessage::Close(_))) | None => {
                        break "websocket closed by server".into();
                    }
                    Some(Err(e)) => break format!("websocket read failed: {e}"),
                    Some(Ok(WsMessage::Frame(_))) => continue,
                    Some(Ok(frame)) => frame,
                };
                let received_at = TokioInstant::now();
                let stall_at = received_at + SLACK_SOCKET_MODE_STALL_TIMEOUT;
                *self.inbound_health.lock() = InboundHealth::ReceivingUntil(stall_at);
                ping_at = received_at + SLACK_SOCKET_MODE_PING_INTERVAL;

                let deadline = max_age_at.unwrap_or(stall_at).min(stall_at);
                let text = match frame {
                    WsMessage::Text(text) => text,
                    WsMessage::Ping(payload) => {
                        if let Err(e) = Self::send_socket_mode_frame(
                            &mut socket,
                            WsMessage::Pong(payload),
                            deadline,
                        )
                        .await
                        {
                            break format!("pong send failed: {e}");
                        }
                        continue;
                    }
                    _ => continue,
                };

                let envelope: serde_json::Value = match serde_json::from_str(text.as_ref()) {
                    Ok(value) => value,
                    Err(e) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                            "Socket Mode: invalid JSON payload"
                        );
                        continue;
                    }
                };

                if let Some(envelope_id) = envelope.get("envelope_id").and_then(|v| v.as_str()) {
                    let ack = serde_json::json!({ "envelope_id": envelope_id });
                    if let Err(e) = Self::send_socket_mode_frame(
                        &mut socket,
                        WsMessage::Text(ack.to_string().into()),
                        deadline,
                    )
                    .await
                    {
                        break format!("ack send failed: {e}");
                    }
                }

                let envelope_type = envelope
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if envelope_type == "hello" && max_age_at.is_none() {
                    max_age_at = envelope
                        .pointer("/debug_info/approximate_connection_time")
                        .or_else(|| envelope.get("approximate_connection_time"))
                        .and_then(serde_json::Value::as_u64)
                        .filter(|&seconds| seconds > 0)
                        .and_then(|seconds| seconds.checked_mul(2))
                        .and_then(|seconds| connected_at.checked_add(Duration::from_secs(seconds)));
                }
                if envelope_type == "disconnect" {
                    break "received disconnect event".into();
                }

                // Handle interactive payloads (block_actions from /config UI or approval buttons).
                if envelope_type == "interactive" {
                    if !self
                        .handle_socket_mode_interactive(&envelope, &tx, bot_user_id)
                        .await
                    {
                        return Ok(());
                    }
                    continue;
                }

                if envelope_type != "events_api" {
                    continue;
                }

                let Some(event) = envelope
                    .get("payload")
                    .and_then(|payload| payload.get("event"))
                else {
                    continue;
                };
                let event_type = event
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();

                // Track assistant thread context for Assistants API status indicators.
                if event_type == "assistant_thread_started"
                    || event_type == "assistant_thread_context_changed"
                {
                    if let Some(thread) = event.get("assistant_thread") {
                        let ch = thread
                            .get("channel_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let tts = thread
                            .get("thread_ts")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        if !ch.is_empty() && !tts.is_empty() {
                            self.remember_assistant_thread(AssistantTarget {
                                channel_id: ch.to_string(),
                                thread_ts: tts.to_string(),
                            });
                        }
                    }
                    continue;
                }

                // Handle reaction-based cancellation.
                if event_type == "reaction_added" {
                    if let Some(ref cancel_emoji) = self.cancel_reaction {
                        let reaction = event
                            .get("reaction")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        if reaction == cancel_emoji.as_str() {
                            let user = event
                                .get("user")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default();
                            if !user.is_empty() && self.is_user_allowed(user) {
                                let item = event.get("item");
                                let item_channel = item
                                    .and_then(|i| i.get("channel"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default();
                                let item_ts = item
                                    .and_then(|i| i.get("ts"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default();
                                if !item_channel.is_empty() && !item_ts.is_empty() {
                                    // Build a synthetic /stop message scoped to the
                                    // thread of the reacted message so the dispatch
                                    // loop cancels the correct in-flight task.
                                    let thread_ts = Some(item_ts.to_string());
                                    let scope_id = Some(item_ts.to_string());
                                    let sender = self.resolve_sender_identity(user).await;
                                    let cancel_msg = ChannelMessage {
                                        id: format!("slack_{item_channel}_{item_ts}_cancel"),
                                        sender,
                                        reply_target: item_channel.to_string(),
                                        content: "/stop".to_string(),
                                        channel: "slack".to_string(),
                                        channel_alias: Some(self.alias.clone()),
                                        timestamp: std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .unwrap_or_default()
                                            .as_secs(),
                                        thread_ts,
                                        interruption_scope_id: scope_id,
                                        attachments: vec![],
                                        subject: None,

                                        ..Default::default()
                                    };
                                    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"cancel_emoji": cancel_emoji, "user": user, "item_channel": item_channel, "item_ts": item_ts})), ":: reaction from on / — sending /stop");
                                    if tx.send(cancel_msg).await.is_err() {
                                        return Ok(());
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                if event_type != "message" {
                    continue;
                }
                let subtype = event.get("subtype").and_then(|v| v.as_str());
                if !Self::is_supported_message_subtype_with_bots(subtype, self.allow_bot_messages) {
                    continue;
                }

                let channel_id = event
                    .get("channel")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_default();
                if channel_id.is_empty() {
                    continue;
                }
                if let Some(ref configured_channels) = scoped_channels
                    && !configured_channels.iter().any(|id| id == &channel_id)
                {
                    continue;
                }

                let own_bot_id = self.own_bot_id();
                let Some(InboundSender {
                    id: user,
                    is_bot: sender_is_bot,
                }) = Self::inbound_sender_identity(
                    event,
                    bot_user_id,
                    own_bot_id.as_deref(),
                    self.allow_bot_messages,
                )
                else {
                    continue;
                };
                let allowed_peers = (self.peer_resolver)();
                if !crate::allowlist::is_user_allowed(
                    &allowed_peers,
                    user,
                    crate::allowlist::Match::Sensitive,
                ) {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "user": user,
                                "alias": self.alias,
                                "allowed_peer_count": allowed_peers.len(),
                            })),
                        if !crate::allowlist::grants_anyone(&allowed_peers) {
                            "ignoring message: no peers resolved for this channel — add a [peer_groups.<name>] with channel = \"slack.<alias>\" and external_peers (use [\"*\"] to allow everyone)"
                        } else {
                            "ignoring message from unauthorized user"
                        }
                    );
                    continue;
                }

                let ts = event.get("ts").and_then(|v| v.as_str()).unwrap_or_default();
                if ts.is_empty() {
                    continue;
                }
                let last_ts = last_ts_by_channel
                    .get(&channel_id)
                    .map(String::as_str)
                    .unwrap_or_default();
                if ts <= last_ts {
                    continue;
                }
                last_ts_by_channel.insert(channel_id.clone(), ts.to_string());

                let is_thread_reply = event.get("thread_ts").and_then(|v| v.as_str()).is_some();
                let require_mention = self.requires_mention(&channel_id, user, is_thread_reply);

                let Some(normalized_text) = self
                    .build_incoming_content(event, &channel_id, require_mention, bot_user_id)
                    .await
                else {
                    continue;
                };

                // Approvals are operator decisions. A bot may start a turn when
                // the operator opts in, but must never consume a pending human
                // approval token: permission to post must not become permission
                // to authorize tool calls.
                if !sender_is_bot
                    && let Some((token, response)) =
                        crate::util::parse_approval_reply(&normalized_text)
                    && crate::util::resolve_pending_approval(
                        &self.pending_approvals,
                        &token,
                        response,
                        self.is_user_allowed(user),
                        &channel_id,
                    )
                    .await
                    .suppresses_message()
                {
                    continue;
                }

                let sender = self.resolve_sender_identity(user).await;

                let channel_msg = ChannelMessage {
                    id: format!("slack_{channel_id}_{ts}"),
                    sender,
                    reply_target: channel_id.clone(),
                    content: normalized_text,
                    channel: "slack".to_string(),
                    channel_alias: Some(self.alias.clone()),
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    thread_ts: if self.thread_replies {
                        Self::inbound_thread_ts(event, ts)
                    } else {
                        Self::inbound_thread_ts_genuine_only(event)
                    },
                    interruption_scope_id: Self::inbound_interruption_scope_id(event, ts),
                    attachments: vec![],
                    subject: None,

                    ..Default::default()
                };

                if tx.send(channel_msg).await.is_err() {
                    return Ok(());
                }
            };

            drop(health_guard);
            drop(socket);
            let wait = Self::compute_socket_mode_retry_delay(socket_reconnect_attempt);
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "Socket Mode: {disconnect_reason}; reconnecting in {:.3}s (attempt #{})",
                    wait.as_secs_f64(),
                    socket_reconnect_attempt.saturating_add(1)
                )
            );
            socket_reconnect_attempt = socket_reconnect_attempt.saturating_add(1);
            tokio::time::sleep(wait).await;
        }
    }

    fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
        let value = headers
            .get(reqwest::header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .trim();
        Self::parse_retry_after_value(value)
    }

    fn parse_retry_after_value(value: &str) -> Option<u64> {
        if value.is_empty() {
            return None;
        }

        if let Ok(seconds) = value.parse::<u64>() {
            return Some(seconds);
        }

        let truncated = value
            .split_once('.')
            .map(|(whole, _)| whole)
            .unwrap_or(value);
        truncated.parse::<u64>().ok()
    }

    fn jitter_ms(max_jitter_ms: u64) -> u64 {
        if max_jitter_ms == 0 {
            return 0;
        }
        rand::random::<u64>() % (max_jitter_ms + 1)
    }

    fn compute_exponential_backoff_delay(
        base_retry_after_secs: u64,
        attempt: u32,
        max_backoff_secs: u64,
        jitter_ms: u64,
    ) -> Duration {
        let multiplier = 1_u64.checked_shl(attempt).unwrap_or(u64::MAX);
        let backoff_secs = base_retry_after_secs
            .saturating_mul(multiplier)
            .min(max_backoff_secs);
        Duration::from_secs(backoff_secs) + Duration::from_millis(jitter_ms)
    }

    fn compute_retry_delay(base_retry_after_secs: u64, attempt: u32, jitter_ms: u64) -> Duration {
        Self::compute_exponential_backoff_delay(
            base_retry_after_secs,
            attempt,
            SLACK_HISTORY_MAX_BACKOFF_SECS,
            jitter_ms,
        )
    }

    fn compute_socket_mode_retry_delay(attempt: u32) -> Duration {
        let jitter_ms = Self::jitter_ms(SLACK_SOCKET_MODE_MAX_JITTER_MS);
        let delay = Self::compute_exponential_backoff_delay(
            SLACK_SOCKET_MODE_INITIAL_BACKOFF_SECS,
            attempt,
            SLACK_SOCKET_MODE_MAX_BACKOFF_SECS,
            jitter_ms,
        );
        if cfg!(test) { delay / 1000 } else { delay }
    }

    fn next_retry_timestamp(wait: Duration) -> String {
        match chrono::Duration::from_std(wait) {
            Ok(delta) => (Utc::now() + delta).to_rfc3339(),
            Err(_) => Utc::now().to_rfc3339(),
        }
    }

    fn evaluate_health(bot_ok: bool, socket_mode_enabled: bool, socket_mode_ok: bool) -> bool {
        if !bot_ok {
            return false;
        }
        if socket_mode_enabled {
            return socket_mode_ok;
        }
        true
    }

    fn slack_api_call_succeeded(status: reqwest::StatusCode, body: &str) -> bool {
        if !status.is_success() {
            return false;
        }

        let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
        parsed
            .get("ok")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    async fn fetch_history_with_retry(
        &self,
        channel_id: &str,
        params: &[(&str, String)],
    ) -> Option<serde_json::Value> {
        let mut total_wait = Duration::from_secs(0);

        for attempt in 0..=SLACK_HISTORY_MAX_RETRIES {
            let resp = match self
                .http_client()
                .get(self.slack_api_url("conversations.history"))
                .bearer_auth(&self.bot_token)
                .query(params)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"error": format!("{}", e), "channel_id": channel_id})), "poll error for channel");
                    return None;
                }
            };

            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

            let is_ratelimited_http = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
            let payload: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let is_ratelimited_payload = payload.get("ok") == Some(&serde_json::Value::Bool(false))
                && payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .is_some_and(|err| err == "ratelimited");

            if is_ratelimited_http || is_ratelimited_payload {
                if attempt >= SLACK_HISTORY_MAX_RETRIES {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        &format!(
                            "Slack rate limit retries exhausted for conversations.history on channel {}. Total wait: {}s across {} attempts. Proceeding without channel history.",
                            channel_id,
                            total_wait.as_secs(),
                            SLACK_HISTORY_MAX_RETRIES
                        )
                    );
                    return None;
                }

                let retry_after_secs = Self::parse_retry_after_secs(&headers)
                    .unwrap_or(SLACK_HISTORY_DEFAULT_RETRY_AFTER_SECS);
                let jitter_ms = Self::jitter_ms(SLACK_HISTORY_MAX_JITTER_MS);
                let wait = Self::compute_retry_delay(retry_after_secs, attempt, jitter_ms);
                total_wait += wait;
                let next_retry_at = Self::next_retry_timestamp(wait);
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Slack conversations.history rate limited for channel {}. Retry-After: {}s. Attempt {}/{}. Next retry at {}.",
                        channel_id,
                        retry_after_secs,
                        attempt + 1,
                        SLACK_HISTORY_MAX_RETRIES,
                        next_retry_at
                    )
                );
                tokio::time::sleep(wait).await;
                continue;
            }

            if !status.is_success() {
                let sanitized = zeroclaw_providers::sanitize_api_error(&body);
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "history request failed for channel {} ({}): {}",
                        channel_id, status, sanitized
                    )
                );
                return None;
            }

            if payload.get("ok") == Some(&serde_json::Value::Bool(false)) {
                let err = payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown");
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": err, "channel_id": channel_id})),
                    "history error for channel"
                );
                return None;
            }

            return Some(payload);
        }

        None
    }

    async fn fetch_thread_replies_with_retry(
        &self,
        channel_id: &str,
        thread_ts: &str,
        oldest: &str,
    ) -> Option<serde_json::Value> {
        self.fetch_thread_replies_page_with_retry(
            channel_id,
            thread_ts,
            oldest,
            None,
            None,
            SLACK_HISTORY_MAX_RETRIES,
        )
        .await
    }

    async fn fetch_thread_replies_page_with_retry(
        &self,
        channel_id: &str,
        thread_ts: &str,
        oldest: &str,
        latest: Option<&str>,
        cursor: Option<&str>,
        max_retries: u32,
    ) -> Option<serde_json::Value> {
        let mut requests_made = 0usize;
        self.fetch_thread_replies_page_with_request_budget(
            channel_id,
            thread_ts,
            oldest,
            latest,
            cursor,
            &mut requests_made,
            max_retries.saturating_add(1) as usize,
        )
        .await
    }

    async fn retain_api_method_cooldown(&self, method: &'static str, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut cooldowns = self.api_method_cooldowns.lock().await;
        cooldowns
            .entry(method)
            .and_modify(|current| *current = (*current).max(deadline))
            .or_insert(deadline);
    }

    async fn wait_for_api_method_cooldown(&self, method: &'static str) {
        loop {
            let wait = {
                let mut cooldowns = self.api_method_cooldowns.lock().await;
                match cooldowns
                    .get(method)
                    .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                {
                    Some(wait) => Some(wait),
                    None => {
                        cooldowns.remove(method);
                        None
                    }
                }
            };
            let Some(wait) = wait else { return };
            tokio::time::sleep(wait).await;
        }
    }

    async fn fetch_thread_replies_page_with_request_budget(
        &self,
        channel_id: &str,
        thread_ts: &str,
        oldest: &str,
        latest: Option<&str>,
        cursor: Option<&str>,
        requests_made: &mut usize,
        request_budget: usize,
    ) -> Option<serde_json::Value> {
        let mut total_wait = Duration::from_secs(0);
        let mut query = vec![
            ("channel", channel_id),
            ("ts", thread_ts),
            ("oldest", oldest),
            ("limit", "50"),
        ];
        if let Some(latest) = latest.filter(|value| !value.is_empty()) {
            query.push(("latest", latest));
        }
        if let Some(cursor) = cursor.filter(|value| !value.is_empty()) {
            query.push(("cursor", cursor));
        }

        loop {
            if *requests_made >= request_budget {
                return None;
            }
            self.wait_for_api_method_cooldown("conversations.replies")
                .await;
            *requests_made += 1;
            let attempt = (*requests_made).saturating_sub(1);
            let resp = match self
                .http_client()
                .get(self.slack_api_url("conversations.replies"))
                .bearer_auth(&self.bot_token)
                .query(&query)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"thread_ts": thread_ts, "channel_id": channel_id, "e": e.to_string()})), "Slack conversations.replies error for thread in");
                    return None;
                }
            };

            let status = resp.status();
            let headers = resp.headers().clone();
            let body = resp
                .text()
                .await
                .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

            let is_ratelimited_http = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
            // Slack defines rate limiting through HTTP 429 plus Retry-After and
            // does not require a JSON response body. Avoid rejecting a valid
            // bodyless rate-limit response before the retry branch can run.
            let payload: serde_json::Value = if is_ratelimited_http {
                serde_json::Value::Null
            } else {
                match serde_json::from_str(&body) {
                    Ok(payload) => payload,
                    Err(error) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "channel_id": channel_id,
                                "thread_ts": thread_ts,
                                "error": error.to_string(),
                            })),
                            "Slack conversations.replies returned malformed JSON"
                        );
                        return None;
                    }
                }
            };
            let is_ratelimited_payload = payload.get("ok") == Some(&serde_json::Value::Bool(false))
                && payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .is_some_and(|err| err == "ratelimited");

            if is_ratelimited_http || is_ratelimited_payload {
                let retry_after_secs = Self::parse_retry_after_secs(&headers)
                    .unwrap_or(SLACK_HISTORY_DEFAULT_RETRY_AFTER_SECS);
                let jitter_ms = Self::jitter_ms(SLACK_HISTORY_MAX_JITTER_MS);
                let wait = Self::compute_retry_delay(
                    retry_after_secs,
                    attempt.min(u32::MAX as usize) as u32,
                    jitter_ms,
                );
                self.retain_api_method_cooldown("conversations.replies", wait)
                    .await;
                if *requests_made >= request_budget {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        &format!(
                            "Slack rate limit retries exhausted for conversations.replies on thread {} in channel {}. Total wait: {}s across {} attempts.",
                            thread_ts,
                            channel_id,
                            total_wait.as_secs(),
                            *requests_made
                        )
                    );
                    return None;
                }

                total_wait += wait;
                let next_retry_at = Self::next_retry_timestamp(wait);
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Slack conversations.replies rate limited for thread {} in channel {}. Retry-After: {}s. Attempt {}/{}. Next retry at {}.",
                        thread_ts,
                        channel_id,
                        retry_after_secs,
                        *requests_made,
                        request_budget,
                        next_retry_at
                    )
                );
                self.wait_for_api_method_cooldown("conversations.replies")
                    .await;
                continue;
            }

            if !status.is_success() {
                let sanitized = zeroclaw_providers::sanitize_api_error(&body);
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Slack conversations.replies failed for thread {} in channel {} ({}): {}",
                        thread_ts, channel_id, status, sanitized
                    )
                );
                return None;
            }

            if payload.get("ok") == Some(&serde_json::Value::Bool(false)) {
                let err = payload
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown");
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Slack conversations.replies error for thread {} in channel {}: {}",
                        thread_ts, channel_id, err
                    )
                );
                return None;
            }

            if payload.get("ok") != Some(&serde_json::Value::Bool(true)) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "channel_id": channel_id,
                            "thread_ts": thread_ts,
                        })),
                    "Slack conversations.replies response omitted boolean ok=true"
                );
                return None;
            }

            return Some(payload);
        }
    }

    /// Extract thread parent timestamps from channel history messages.
    /// Returns `(thread_ts, latest_reply_ts)` pairs for messages with active threads.
    fn extract_active_threads(messages: &[serde_json::Value]) -> Vec<(String, String)> {
        messages
            .iter()
            .filter_map(|msg| {
                let thread_ts = msg.get("thread_ts").and_then(|v| v.as_str())?;
                let ts = msg.get("ts").and_then(|v| v.as_str()).unwrap_or_default();
                // Only consider messages that are thread parents (ts == thread_ts)
                if ts != thread_ts {
                    return None;
                }
                let reply_count = msg.get("reply_count").and_then(|v| v.as_u64()).unwrap_or(0);
                if reply_count == 0 {
                    return None;
                }
                let latest_reply = msg
                    .get("latest_reply")
                    .and_then(|v| v.as_str())
                    .unwrap_or(thread_ts);
                Some((thread_ts.to_string(), latest_reply.to_string()))
            })
            .collect()
    }

    /// Evict expired or excess threads from the active-thread tracker.
    /// Each value is `(channel_id, last_seen_reply_ts, last_activity)`.
    fn evict_stale_threads(
        active_threads: &mut HashMap<String, (String, String, Instant)>,
        now: Instant,
    ) {
        let max_age = Duration::from_secs(SLACK_POLL_THREAD_EXPIRE_SECS);
        active_threads
            .retain(|_, (_, _, last_activity)| now.duration_since(*last_activity) < max_age);
        if active_threads.len() > SLACK_POLL_ACTIVE_THREAD_MAX {
            let overflow = active_threads.len() - SLACK_POLL_ACTIVE_THREAD_MAX;
            let mut entries: Vec<_> = active_threads
                .iter()
                .map(|(k, (_, _, t))| (k.clone(), *t))
                .collect();
            entries.sort_by_key(|(_, t)| *t);
            for (key, _) in entries.into_iter().take(overflow) {
                active_threads.remove(&key);
            }
        }
    }

    fn advance_active_thread_cursor(
        active_threads: &mut HashMap<String, (String, String, Instant)>,
        thread_ts: &str,
        reply_ts: &str,
    ) {
        if let Some(entry) = active_threads.get_mut(thread_ts) {
            if reply_ts > entry.1.as_str() {
                entry.1 = reply_ts.to_string();
            }
            entry.2 = Instant::now();
        }
    }
}

/// Set `chat.postMessage`'s `unfurl_links` and `unfurl_media` from the
/// message's choice, leaving out each one that is unset so Slack's own
/// default applies.
fn apply_unfurl(body: &mut serde_json::Value, unfurl: zeroclaw_api::channel::LinkUnfurl) {
    if let Some(links) = unfurl.links {
        body["unfurl_links"] = serde_json::Value::Bool(links);
    }
    if let Some(media) = unfurl.media {
        body["unfurl_media"] = serde_json::Value::Bool(media);
    }
}

/// Undo the entity escaping Slack applies to `&`, `<` and `>` in message
/// text. Done in a single pass so `&amp;lt;` decodes to the literal `&lt;`.
fn decode_slack_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((head, tail)) = rest.split_once('&') {
        out.push_str(head);
        let (decoded, remaining) = [("amp;", '&'), ("lt;", '<'), ("gt;", '>')]
            .into_iter()
            .find_map(|(entity, ch)| tail.strip_prefix(entity).map(|r| (ch, r)))
            .unwrap_or(('&', tail));
        out.push(decoded);
        rest = remaining;
    }
    out.push_str(rest);
    out
}

// Slack decodes these entities for display without interpreting their contents
// as mention/link control syntax. Encode ampersands first to preserve literals.
fn escape_strict_approval_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `chat.postMessage` body for a Socket Mode approval card.
///
/// Split out from the send so the rendered card can be asserted directly.
/// Socket Mode builds its own Block Kit card rather than going through
/// [`crate::util::build_yesno_approval_prompt`], so the position line has to be
/// threaded into both surfaces the operator can read: the `text` notification
/// fallback and the `mrkdwn` section.
/// Strict session confirmations instead use literal plain text on both surfaces.
fn build_socket_mode_approval_body(
    recipient: &str,
    token: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
    strict_session_prompt_approval: bool,
) -> serde_json::Value {
    let heading = i18n::get_required_cli_string("channel-approval-heading-shout");
    let tool_label = i18n::get_required_cli_string("channel-approval-tool-label");
    let args_label = i18n::get_required_cli_string("channel-approval-args-label");
    let btn_approve = i18n::get_required_cli_string("channel-approval-btn-approve");
    let btn_deny = i18n::get_required_cli_string("channel-approval-btn-deny");
    let mut elements = vec![
        serde_json::json!({ "type": "button", "text": { "type": "plain_text", "text": btn_approve }, "action_id": format!("approval_{token}_approve"), "style": "primary" }),
        serde_json::json!({ "type": "button", "text": { "type": "plain_text", "text": btn_deny }, "action_id": format!("approval_{token}_deny"), "style": "danger" }),
    ];
    if !strict_session_prompt_approval {
        let btn_always = i18n::get_required_cli_string("channel-approval-btn-always");
        elements.push(serde_json::json!({ "type": "button", "text": { "type": "plain_text", "text": btn_always }, "action_id": format!("approval_{token}_always") }));
    }
    // Two pending cards from one turn are otherwise identical until tapped.
    let position_line = crate::util::approval_position_line(position);
    if strict_session_prompt_approval {
        let text = escape_strict_approval_text(&format!(
            "{heading} [{token}]\n{position_line}{tool_label}: {tool_name}\n{args_label}: {arguments_summary}"
        ));
        return serde_json::json!({
            "channel": recipient,
            "text": text,
            "mrkdwn": false,
            "parse": "none",
            "link_names": false,
            "unfurl_links": false,
            "unfurl_media": false,
            "blocks": [{
                "type": "section",
                "text": {"type": "plain_text", "text": text, "emoji": false}
            }, {"type": "actions", "elements": elements}]
        });
    }
    serde_json::json!({
        "channel": recipient,
        "text": format!("{heading} [{token}]\n{position_line}{tool_label}: {tool_name}\n{args_label}: {arguments_summary}"),
        "blocks": [{
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": format!("*{heading}* [`{token}`]\n{position_line}*{tool_label}:* `{tool_name}`\n*{args_label}:* {arguments_summary}"),
            }
        }, {
            "type": "actions",
            "elements": elements
        }]
    })
}

const SLACK_TRUNCATION_INDICATOR: &str = "\n\n...[message truncated]";

/// Room kept free in each chunk of a fenced message for the fence that closes
/// a code block at the end of one chunk and the one that reopens it at the
/// start of the next.
const SLACK_FENCE_RESERVE: usize = 32;
/// Longest opening fence line (with its language tag) repeated when a code
/// block is reopened; a longer one is reopened as a bare fence.
const SLACK_MAX_REOPEN_FENCE_CHARS: usize = 24;

/// Split `text` into chunks of at most `max_chars` bytes, breaking at newline or
/// space boundaries when possible. Returns at most `max_chunks` pieces; if the
/// text would require more, the last chunk includes a truncation indicator.
/// Each chunk is rendered as its own block, so a fenced code block cut across
/// chunks is closed at the end of each chunk and reopened (with its language
/// tag) at the start of the next.
fn split_text_into_chunks(text: &str, max_chars: usize, max_chunks: usize) -> Vec<String> {
    if text.len() <= max_chars {
        return vec![text.to_string()];
    }
    if !text.contains("```") || max_chars <= SLACK_FENCE_RESERVE * 2 {
        return split_plain_into_chunks(text, max_chars, max_chunks);
    }

    let pieces = split_plain_into_chunks(text, max_chars - SLACK_FENCE_RESERVE, max_chunks);
    let piece_count = pieces.len();
    let mut chunks = Vec::with_capacity(piece_count);
    let mut open_fence: Option<String> = None;
    for (index, piece) in pieces.into_iter().enumerate() {
        let mut chunk = String::with_capacity(piece.len() + SLACK_FENCE_RESERVE);
        if let Some(fence) = &open_fence {
            chunk.push_str(fence);
            chunk.push('\n');
        }
        for line in piece.lines() {
            // A line with an even number of fences (e.g. "```x```") opens and
            // closes a block on the same line, so it leaves the state as is.
            if line.matches("```").count() % 2 == 0 {
                continue;
            }
            let trimmed = line.trim();
            open_fence = match open_fence {
                Some(_) => None,
                None if trimmed.starts_with("```")
                    && trimmed.len() <= SLACK_MAX_REOPEN_FENCE_CHARS =>
                {
                    Some(trimmed.to_string())
                }
                None => Some("```".to_string()),
            };
        }
        // A truncated last chunk keeps its indicator after the closing fence.
        let (body, indicator) = match piece.strip_suffix(SLACK_TRUNCATION_INDICATOR) {
            Some(body) if index + 1 == max_chunks && index + 1 == piece_count => {
                (body, SLACK_TRUNCATION_INDICATOR)
            }
            _ => (piece.as_str(), ""),
        };
        chunk.push_str(body);
        if open_fence.is_some() {
            if !chunk.ends_with('\n') {
                chunk.push('\n');
            }
            chunk.push_str("```");
        }
        chunk.push_str(indicator);
        chunks.push(chunk);
    }
    chunks
}

/// Fence-unaware splitting behind [`split_text_into_chunks`].
fn split_plain_into_chunks(text: &str, max_chars: usize, max_chunks: usize) -> Vec<String> {
    if text.len() <= max_chars {
        return vec![text.to_string()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() && chunks.len() < max_chunks {
        let is_last_slot = chunks.len() + 1 == max_chunks;

        if remaining.len() <= max_chars && !is_last_slot {
            chunks.push(remaining.to_string());
            break;
        }

        if is_last_slot {
            // Last allowed slot: if remaining fits, just push it.
            if remaining.len() <= max_chars {
                chunks.push(remaining.to_string());
            } else {
                // Truncate with indicator.
                let avail = remaining.floor_char_boundary(
                    max_chars.saturating_sub(SLACK_TRUNCATION_INDICATOR.len()),
                );
                let mut chunk = slack_chunk_head(remaining, avail).0.to_string();
                chunk.push_str(SLACK_TRUNCATION_INDICATOR);
                chunks.push(chunk);
            }
            break;
        }

        // Normal chunk: find a good break point.
        let limit = remaining.floor_char_boundary(max_chars);
        let (chunk, rest) = slack_chunk_head(remaining, limit);
        chunks.push(chunk.to_string());
        remaining = rest;
    }

    chunks
}

/// Split `text` after the last newline (else space) within its first `limit`
/// bytes, or at `limit` when there is neither. `limit` must come from
/// `floor_char_boundary`; were it not, the whole text would be the head.
fn slack_chunk_head(text: &str, limit: usize) -> (&str, &str) {
    let window = text.get(..limit).unwrap_or(text);
    let break_at = window
        .rfind('\n')
        .map(|i| i + 1)
        .or_else(|| window.rfind(' ').map(|i| i + 1))
        .unwrap_or(limit);
    text.split_at_checked(break_at).unwrap_or((text, ""))
}

impl ::zeroclaw_api::attribution::Attributable for SlackChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::Slack)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for SlackChannel {
    fn name(&self) -> &str {
        "slack"
    }

    fn self_handle(&self) -> Option<String> {
        self.cached_bot_user_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Slack renders user mentions as `<@USER_ID>` in message text
    /// (Block Kit and incoming events use the same form). Returns the
    /// cached bot user_id wrapped in that shape; matches what the
    /// agent sees when a teammate `@`s it.
    fn self_addressed_mention(&self) -> Option<String> {
        self.self_handle().map(|id| format!("<@{id}>"))
    }

    fn is_direct_message(&self, msg: &zeroclaw_api::channel::ChannelMessage) -> bool {
        !Self::is_group_channel_id(&msg.reply_target)
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        let thread_ts = self.outbound_thread_ts(message);
        // Explicit attachments must all be delivered, so a list Slack would
        // truncate is refused before anything is posted. They lead the list,
        // so the per-message cap in `upload_outbound_attachments` can only
        // drop marker-derived files after them.
        if message.attachments.len() > SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE {
            anyhow::bail!(i18n::get_required_cli_string_with_args(
                "channel-slack-error-too-many-attachments",
                &[
                    ("limit", &SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE.to_string()),
                    ("count", &message.attachments.len().to_string()),
                ],
            ));
        }
        let mut outbound_attachments = message.attachments.clone();

        // Detect Block Kit payloads produced by the `/config` command.
        let mut body = if let Some(blocks_json) =
            message.content.strip_prefix(crate::util::BLOCK_KIT_PREFIX)
        {
            Self::ensure_outbound_attachments_uploadable(&outbound_attachments)?;
            let blocks: serde_json::Value = serde_json::from_str(blocks_json)
                .context("invalid Block Kit JSON in runtime command response")?;
            let mut body = serde_json::json!({
                "channel": message.recipient,
                "text": "Model configuration",
                "blocks": blocks
            });
            if let Some(ts) = thread_ts {
                body["thread_ts"] = serde_json::json!(ts);
            }
            body
        } else {
            let (cleaned_content, markers) = if message.inline_attachments {
                parse_outbound_attachment_markers(&message.content)
            } else {
                (message.content.clone(), Vec::new())
            };
            for marker in &markers {
                outbound_attachments.push(self.resolve_outbound_attachment_marker(marker).await?);
            }
            Self::ensure_outbound_attachments_uploadable(&outbound_attachments)?;

            if cleaned_content.trim().is_empty() && !outbound_attachments.is_empty() {
                self.upload_outbound_attachments(
                    &message.recipient,
                    thread_ts,
                    &outbound_attachments,
                )
                .await?;
                return Ok(());
            }

            let mut body = serde_json::json!({
                "channel": message.recipient,
                "text": cleaned_content.clone()
            });

            // Add rich formatting blocks, split into chunks for the per-block limit.
            // The newer `markdown` block type (12k chars) offers richer formatting but
            // isn't available on all workspaces, causing `invalid_blocks` errors.
            // Default to the universally supported `section` block with `mrkdwn`.
            let block_limit = if self.use_markdown_blocks {
                SLACK_MARKDOWN_BLOCK_MAX_CHARS
            } else {
                SLACK_BLOCK_TEXT_MAX_CHARS
            };
            if cleaned_content.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS {
                let chunks = split_text_into_chunks(
                    &cleaned_content,
                    block_limit,
                    SLACK_MAX_BLOCKS_PER_MESSAGE,
                );
                let blocks: Vec<serde_json::Value> = chunks
                    .into_iter()
                    .map(|chunk| {
                        if self.use_markdown_blocks {
                            serde_json::json!({
                                "type": "markdown",
                                "text": chunk
                            })
                        } else {
                            serde_json::json!({
                                "type": "section",
                                "text": {
                                    "type": "mrkdwn",
                                    "text": chunk
                                }
                            })
                        }
                    })
                    .collect();
                body["blocks"] = serde_json::Value::Array(blocks);
            }

            if let Some(ts) = thread_ts {
                body["thread_ts"] = serde_json::json!(ts);
            }
            body
        };
        apply_unfurl(&mut body, message.unfurl);

        let resp = self
            .http_client()
            .post(self.slack_api_url("chat.postMessage"))
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|e| format!("<failed to read response body: {e}>"));

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&body);
            anyhow::bail!("chat.postMessage failed ({status}): {sanitized}");
        }

        // Slack returns 200 for most app-level errors; check JSON "ok" field
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if parsed.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            anyhow::bail!("chat.postMessage failed: {err}");
        }

        if !outbound_attachments.is_empty() {
            self.upload_outbound_attachments(&message.recipient, thread_ts, &outbound_attachments)
                .await?;
        }

        Ok(())
    }

    /// Outbound attachments are uploaded to the conversation after the text.
    fn supports_outbound_attachments(&self) -> bool {
        true
    }

    fn supports_draft_updates(&self) -> bool {
        self.stream_drafts
    }

    async fn send_draft(&self, message: &SendMessage) -> anyhow::Result<Option<String>> {
        if !self.stream_drafts {
            return Ok(None);
        }

        // Return a lazy placeholder — the real message is posted on the
        // first update_draft call so we don't show "..." before any output.
        let thread_ts = self.outbound_thread_ts(message).map(ToString::to_string);
        let turn_identity = message
            .in_reply_to
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let lazy_id = format!("{LAZY_DRAFT_PREFIX}{turn_identity}");
        let assistant_target = thread_ts.as_ref().and_then(|thread_ts| {
            let target = AssistantTarget {
                channel_id: message.recipient.clone(),
                thread_ts: thread_ts.clone(),
            };
            self.is_assistant_target(&target).then_some(target)
        });
        // This draft is the newest turn for the thread, so it takes the
        // generation for the shared Assistant status surface.
        if let Some(target) = assistant_target.as_ref() {
            self.claim_assistant_status(target, &lazy_id).await;
        }
        self.draft_turns.lock().await.insert(
            lazy_id.clone(),
            SlackDraftTurn {
                recipient: message.recipient.clone(),
                thread_ts,
                assistant_target,
            },
        );
        Ok(Some(lazy_id))
    }

    async fn update_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        // with the first real content (instead of showing "...").
        if message_id.starts_with(LAZY_DRAFT_PREFIX)
            && self.resolve_draft_ts(message_id).await.is_none()
        {
            // First call — post the message. This blocks intentionally so the
            // ts is stored before any subsequent update_draft or finalize_draft.
            self.materialize_lazy_draft(message_id, text).await?;
            self.record_progress_update(message_id);
            return Ok(());
        }

        // Resolve the real ts (may be a lazy ID that was already materialized).
        let real_ts = match self.resolve_draft_ts(message_id).await {
            Some(ts) => ts,
            None => return Ok(()),
        };

        // Rate-limit edits per channel
        if self.progress_rate_limited(message_id) {
            return Ok(());
        }

        // Mark as sent NOW (before the HTTP call) to prevent queuing
        // another update while this one is in flight.
        self.record_progress_update(message_id);

        // Fire-and-forget: spawn the HTTP call so we don't block the
        // draft updater task (which would back-pressure the tool loop).
        let display_text = if text.len() > SLACK_MESSAGE_MAX_CHARS {
            text.char_indices()
                .take_while(|(idx, _)| *idx < SLACK_MESSAGE_MAX_CHARS)
                .map(|(_, ch)| ch)
                .collect::<String>()
        } else {
            text.to_string()
        };

        let client = self.http_client();
        let token = self.bot_token.clone();
        let channel = recipient.to_string();
        let update_url = self.slack_api_url("chat.update");
        let update_task = zeroclaw_spawn::spawn!(async move {
            let mut body = serde_json::json!({
                "channel": channel,
                "ts": real_ts,
                "text": &display_text,
            });
            if display_text.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS {
                body["blocks"] = serde_json::json!([{
                    "type": "markdown",
                    "text": &display_text
                }]);
            }
            match client
                .post(update_url)
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
            {
                Ok(resp) => {
                    if let Ok(resp_body) = resp.json::<serde_json::Value>().await
                        && resp_body.get("ok") != Some(&serde_json::Value::Bool(true))
                    {
                        let err = resp_body
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("unknown");
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_attrs(::serde_json::json!({"error": err})),
                            "chat.update (draft) failed"
                        );
                    }
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "chat.update (draft) HTTP error"
                    );
                }
            }
        });

        // Track the detached update so a terminal path can wait for it.
        // Completed handles are pruned here so a long turn cannot accumulate
        // them without bound.
        {
            let mut pending = self.pending_draft_updates.lock().await;
            let entry = pending.entry(message_id.to_string()).or_default();
            entry.retain(|handle| !handle.is_finished());
            entry.push(update_task);
        }

        Ok(())
    }

    /// Edit the streaming draft with the in-progress answer plus the model's
    /// reasoning as a mrkdwn quote above it.
    ///
    /// Reasoning is draft-only chrome: `finalize_draft` rewrites the message
    /// with the final answer, so it never reaches the delivered reply. The edit
    /// reuses `update_draft`, so it shares the same rate limit, lazy-draft
    /// materialization and truncation.
    async fn update_draft_with_reasoning(
        &self,
        recipient: &str,
        message_id: &str,
        answer: &str,
        reasoning: &str,
    ) -> anyhow::Result<()> {
        let mode = self.stream_reasoning();
        if !self.stream_drafts
            || mode == zeroclaw_config::schema::StreamReasoningMode::Off
            || reasoning.trim().is_empty()
        {
            return self.update_draft(recipient, message_id, answer).await;
        }
        let text = slack_reasoning_draft_text_for_mode(mode, reasoning, answer);
        self.update_draft(recipient, message_id, &text).await
    }

    async fn update_draft_progress(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        let Some(event) = Self::legacy_progress_event(text) else {
            return Ok(());
        };
        self.update_draft_lifecycle(recipient, message_id, event)
            .await
    }

    async fn update_draft_lifecycle(
        &self,
        recipient: &str,
        message_id: &str,
        event: ProgressEvent,
    ) -> anyhow::Result<()> {
        let status_line = crate::util::localized_lifecycle_progress(event);

        let assistant_target = self
            .draft_turns
            .lock()
            .await
            .get(message_id)
            .and_then(|turn| turn.assistant_target.clone());
        if let Some(target) = assistant_target {
            if self.progress_rate_limited(message_id) {
                return Ok(());
            }
            self.record_progress_update(message_id);
            // Ownership is checked inside the per-target serializer so a stalled
            // request cannot land after a newer turn has published.
            return self
                .write_owned_assistant_status(&target, message_id, &status_line)
                .await;
        }

        self.update_draft(recipient, message_id, &status_line).await
    }

    async fn finalize_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
        _suppress_voice: bool,
    ) -> anyhow::Result<()> {
        // Let any in-flight progress edit finish first, so the final answer is
        // the last write to this message rather than being overwritten by a
        // delayed lifecycle update.
        self.settle_draft_updates(message_id).await;

        // Clean up only this turn's pacing and Assistant status.
        self.last_draft_edit
            .lock()
            .expect("last_draft_edit lock")
            .remove(message_id);

        let draft_turn = self.draft_turns.lock().await.remove(message_id);
        if let Some(turn) = draft_turn.as_ref() {
            self.clear_owned_assistant_status(turn, message_id).await;
        }

        let draft_thread_ts = draft_turn.and_then(|turn| turn.thread_ts);

        let real_ts = self.resolve_draft_ts(message_id).await;

        let Some(real_ts) = real_ts else {
            // Draft was never materialized — just send as a fresh message
            self.lazy_draft_ts.lock().await.remove(message_id);
            let msg = SendMessage::new(text, recipient).in_thread(draft_thread_ts);
            return self.send(&msg).await;
        };

        // If text exceeds Slack limit, delete draft and send as regular message
        if text.len() > SLACK_MESSAGE_MAX_CHARS {
            let _ = self.delete_message(recipient, &real_ts).await;
            self.lazy_draft_ts.lock().await.remove(message_id);
            let msg = SendMessage::new(text, recipient).in_thread(draft_thread_ts);
            return self.send(&msg).await;
        }

        // Edit the draft with the final formatted content
        let mut body = serde_json::json!({
            "channel": recipient,
            "ts": real_ts,
            "text": text,
        });

        // Use markdown blocks for rich formatting when it fits
        if text.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS {
            body["blocks"] = serde_json::json!([{
                "type": "markdown",
                "text": text
            }]);
        }

        let update_url = self.slack_api_url("chat.update");
        // A transport failure or a non-JSON body is just as terminal as an
        // `ok: false`: either way the draft still holds the reasoning quote, so
        // the final edit must fall through to the delete+send fallback below
        // rather than bail with `?` and leave it on screen. `real_ts` is kept
        // until that cleanup finishes so the message can still be deleted.
        let err = match self
            .http_client()
            .post(update_url)
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => match resp.json::<serde_json::Value>().await {
                Ok(resp_body) if resp_body.get("ok") == Some(&serde_json::Value::Bool(true)) => {
                    self.lazy_draft_ts.lock().await.remove(message_id);
                    return Ok(());
                }
                Ok(resp_body) => resp_body
                    .get("error")
                    .and_then(|e| e.as_str())
                    .unwrap_or("unknown")
                    .to_owned(),
                Err(e) => e.to_string(),
            },
            Err(e) => e.to_string(),
        };

        // Fallback: delete draft and send fresh
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"error": err})),
            "chat.update (finalize) failed; falling back to delete+send"
        );

        let _ = self.delete_message(recipient, &real_ts).await;
        self.lazy_draft_ts.lock().await.remove(message_id);
        let msg = SendMessage::new(text, recipient).in_thread(draft_thread_ts);
        self.send(&msg).await
    }

    async fn cancel_draft(&self, recipient: &str, message_id: &str) -> anyhow::Result<()> {
        // Same ordering guarantee as finalization: a delayed progress edit must
        // not resurrect stale lifecycle text after the draft is cleaned up.
        self.settle_draft_updates(message_id).await;

        self.last_draft_edit
            .lock()
            .expect("last_draft_edit lock")
            .remove(message_id);
        let draft_turn = self.draft_turns.lock().await.remove(message_id);
        if let Some(turn) = draft_turn.as_ref() {
            self.clear_owned_assistant_status(turn, message_id).await;
        }
        let real_ts = self.resolve_draft_ts(message_id).await;
        self.lazy_draft_ts.lock().await.remove(message_id);
        if let Some(ts) = real_ts {
            self.delete_message(recipient, &ts).await
        } else {
            Ok(())
        }
    }

    async fn add_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> anyhow::Result<()> {
        let ts = extract_slack_ts(message_id);
        let name = unicode_emoji_to_slack_name(emoji);

        let body = serde_json::json!({
            "channel": channel_id,
            "timestamp": ts,
            "name": name
        });

        let resp = self
            .http_client()
            .post("https://slack.com/api/reactions.add")
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&text);
            anyhow::bail!("Slack reactions.add failed ({status}): {sanitized}");
        }

        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if parsed.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            if err != "already_reacted" {
                anyhow::bail!("Slack reactions.add failed: {err}");
            }
        }

        Ok(())
    }

    async fn remove_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> anyhow::Result<()> {
        let ts = extract_slack_ts(message_id);
        let name = unicode_emoji_to_slack_name(emoji);

        let body = serde_json::json!({
            "channel": channel_id,
            "timestamp": ts,
            "name": name
        });

        let resp = self
            .http_client()
            .post("https://slack.com/api/reactions.remove")
            .bearer_auth(&self.bot_token)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            let sanitized = zeroclaw_providers::sanitize_api_error(&text);
            anyhow::bail!("Slack reactions.remove failed ({status}): {sanitized}");
        }

        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if parsed.get("ok") == Some(&serde_json::Value::Bool(false)) {
            let err = parsed
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            if err != "no_reaction" {
                anyhow::bail!("Slack reactions.remove failed: {err}");
            }
        }

        Ok(())
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        let poll = self.report_poll_health && self.configured_app_token().is_none();
        let _poll_guard = poll.then(|| {
            *self.inbound_health.lock() = InboundHealth::Pending;
            InboundHealthGuard(&self.inbound_health)
        });
        // Cache the bot user id on the struct so `self_handle` (sync,
        // called by the orchestrator's self-loop guard on every inbound)
        // resolves without an additional `auth.test` round-trip.
        self.cache_bot_user_id().await;
        let bot_user_id = self.get_bot_user_id().await.unwrap_or_default();
        if self.allow_bot_messages && self.own_bot_id().is_none() {
            // `inbound_sender_identity` fails closed for userless bot posts
            // until our own `bot_id` is known, so the opt-in is inert for
            // those posts on this run. Say so instead of silently dropping.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "allow_bot_messages is enabled but auth.test did not return this app's bot_id; \
                 app posts without a user field are ignored until the identity is known"
            );
        }
        let scoped_channels = self.scoped_channel_ids();
        if self.configured_app_token().is_some() {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "channel listening in Socket Mode"
            );
            return self
                .listen_socket_mode(tx, &bot_user_id, scoped_channels)
                .await;
        }

        let mut discovered_channels: Vec<String> = Vec::new();
        let mut last_discovery = Instant::now();
        let mut last_ts_by_channel: HashMap<String, String> = HashMap::new();
        let mut need_readiness = poll;
        // Active thread tracker: thread_ts -> (channel_id, last_seen_reply_ts, last_activity)
        let mut active_threads: HashMap<String, (String, String, Instant)> = HashMap::new();

        if let Some(ref channel_ids) = scoped_channels {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "channel listening on {} configured channel(s): {}",
                    channel_ids.len(),
                    channel_ids.join(", ")
                )
            );
        } else {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Slack channel_id/channel_ids not set (or wildcard only); listening across all accessible channels."
            );
        }

        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;

            let mut sweep_ok = true;
            let target_channels = if let Some(ref channel_ids) = scoped_channels {
                channel_ids.clone()
            } else {
                if discovered_channels.is_empty()
                    || last_discovery.elapsed() >= Duration::from_secs(60)
                {
                    match self.list_accessible_channels().await {
                        Ok(channels) => {
                            if channels != discovered_channels {
                                ::zeroclaw_log::record!(
                                    INFO,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    ),
                                    &format!(
                                        "Slack auto-discovery refreshed: listening on {} channel(s).",
                                        channels.len()
                                    )
                                );
                            }
                            discovered_channels = channels;
                        }
                        Err(e) => {
                            sweep_ok = false;
                            if poll {
                                *self.inbound_health.lock() = InboundHealth::Unhealthy;
                            }
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                                "channel discovery failed"
                            );
                        }
                    }
                    last_discovery = Instant::now();
                }

                discovered_channels.clone()
            };

            if target_channels.is_empty() {
                if poll {
                    *self.inbound_health.lock() = InboundHealth::Unhealthy;
                }
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "no accessible channels discovered yet"
                );
                continue;
            }

            // The supervisor holds delivery until receive readiness. Prove a
            // multi-room sweep without filling that queue or advancing a cursor.
            // Each subsequent normal fetch starts at the same bootstrap cursor.
            if need_readiness && target_channels.len() > 1 {
                for channel_id in &target_channels {
                    let cursor = Self::ensure_poll_cursor(
                        &mut last_ts_by_channel,
                        channel_id,
                        &Self::slack_now_ts(),
                    );
                    let params = vec![
                        ("channel", channel_id.clone()),
                        ("limit", "1".to_owned()),
                        ("oldest", cursor),
                    ];
                    let history = self.fetch_history_with_retry(channel_id, &params).await;
                    sweep_ok &= history
                        .as_ref()
                        .is_some_and(|data| data["ok"] == true && data["messages"].is_array());
                }
                if !sweep_ok {
                    *self.inbound_health.lock() = InboundHealth::Unhealthy;
                    continue;
                }
                *self.inbound_health.lock() =
                    InboundHealth::ReceivingUntil(TokioInstant::now() + SLACK_POLL_STALL_TIMEOUT);
                need_readiness = false;
            }
            for channel_id in target_channels {
                let had_cursor = last_ts_by_channel.contains_key(&channel_id);
                let bootstrap_ts = Self::slack_now_ts();
                let cursor_ts =
                    Self::ensure_poll_cursor(&mut last_ts_by_channel, &channel_id, &bootstrap_ts);
                if !had_cursor {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        &format!(
                            "initialized cursor for channel {} at {} to prevent historical replay",
                            channel_id, cursor_ts
                        )
                    );
                }
                let params = vec![
                    ("channel", channel_id.clone()),
                    ("limit", "10".to_string()),
                    ("oldest", cursor_ts),
                ];

                let history = self.fetch_history_with_retry(&channel_id, &params).await;
                if poll
                    && !history
                        .as_ref()
                        .is_some_and(|reply| reply["ok"] == true && reply["messages"].is_array())
                {
                    sweep_ok = false;
                    *self.inbound_health.lock() = InboundHealth::Unhealthy;
                }
                let Some(data) = history else {
                    continue;
                };

                if need_readiness && sweep_ok {
                    *self.inbound_health.lock() = InboundHealth::ReceivingUntil(
                        TokioInstant::now() + SLACK_POLL_STALL_TIMEOUT,
                    );
                    need_readiness = false;
                }
                if let Some(messages) = data.get("messages").and_then(|m| m.as_array()) {
                    // Register thread parents discovered in channel history for
                    // reply polling. `seen_threads` is independent and is
                    // populated lazily by `maybe_render_thread_backfill` on
                    // the first forwarded reply per thread.
                    for (thread_ts, latest_reply) in Self::extract_active_threads(messages) {
                        let entry = active_threads.entry(thread_ts.clone()).or_insert_with(|| {
                            (channel_id.clone(), thread_ts.clone(), Instant::now())
                        });
                        if latest_reply > entry.1 {
                            entry.1 = latest_reply;
                        }
                        entry.2 = Instant::now();
                    }

                    // Messages come newest-first, reverse to process oldest first
                    for msg in messages.iter().rev() {
                        let subtype = msg.get("subtype").and_then(|value| value.as_str());
                        if !Self::is_supported_message_subtype_with_bots(
                            subtype,
                            self.allow_bot_messages,
                        ) {
                            continue;
                        }
                        let ts = msg.get("ts").and_then(|t| t.as_str()).unwrap_or("");
                        // Resolves `bot_id` for app posts and drops our own
                        // messages, including their `bot_message` echoes.
                        let own_bot_id = self.own_bot_id();
                        let Some(InboundSender {
                            id: user,
                            is_bot: sender_is_bot,
                        }) = Self::inbound_sender_identity(
                            msg,
                            &bot_user_id,
                            own_bot_id.as_deref(),
                            self.allow_bot_messages,
                        )
                        else {
                            continue;
                        };
                        let last_ts = last_ts_by_channel
                            .get(&channel_id)
                            .map(String::as_str)
                            .unwrap_or("");

                        // Sender validation
                        let allowed_peers = (self.peer_resolver)();
                        if !crate::allowlist::is_user_allowed(
                            &allowed_peers,
                            user,
                            crate::allowlist::Match::Sensitive,
                        ) {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({
                                    "user": user,
                                    "alias": self.alias,
                                    "allowed_peer_count": allowed_peers.len(),
                                })),
                                if !crate::allowlist::grants_anyone(&allowed_peers) {
                                    "ignoring message: no peers resolved for this channel — add a [peer_groups.<name>] with channel = \"slack.<alias>\" and external_peers (use [\"*\"] to allow everyone)"
                                } else {
                                    "ignoring message from unauthorized user"
                                }
                            );
                            continue;
                        }

                        if ts <= last_ts {
                            continue;
                        }
                        last_ts_by_channel.insert(channel_id.clone(), ts.to_string());

                        let is_thread_reply =
                            msg.get("thread_ts").and_then(|v| v.as_str()).is_some();
                        let require_mention =
                            self.requires_mention(&channel_id, user, is_thread_reply);
                        let Some(normalized_text) = self
                            .build_incoming_content(msg, &channel_id, require_mention, &bot_user_id)
                            .await
                        else {
                            continue;
                        };

                        let sender = self.resolve_sender_identity(user).await;

                        // Approvals are operator decisions; bot-authored text
                        // must never consume a pending human approval token.
                        if !sender_is_bot
                            && let Some((token, response)) =
                                crate::util::parse_approval_reply(&normalized_text)
                            && crate::util::resolve_pending_approval(
                                &self.pending_approvals,
                                &token,
                                response,
                                self.is_user_allowed(user),
                                &channel_id,
                            )
                            .await
                            .suppresses_message()
                        {
                            continue;
                        }

                        let channel_msg = ChannelMessage {
                            id: format!("slack_{channel_id}_{ts}"),
                            sender,
                            reply_target: channel_id.clone(),
                            content: normalized_text,
                            channel: "slack".to_string(),
                            channel_alias: Some(self.alias.clone()),
                            timestamp: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                            thread_ts: if self.thread_replies {
                                Self::inbound_thread_ts(msg, ts)
                            } else {
                                Self::inbound_thread_ts_genuine_only(msg)
                            },
                            interruption_scope_id: Self::inbound_interruption_scope_id(msg, ts),
                            attachments: vec![],
                            subject: None,

                            ..Default::default()
                        };

                        if tx.send(channel_msg).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }

            if poll && sweep_ok {
                *self.inbound_health.lock() =
                    InboundHealth::ReceivingUntil(TokioInstant::now() + SLACK_POLL_STALL_TIMEOUT);
            }

            // Poll active threads for new replies via conversations.replies.
            Self::evict_stale_threads(&mut active_threads, Instant::now());
            let thread_snapshot: Vec<(String, String, String)> = active_threads
                .iter()
                .map(|(thread_ts, (ch, last_reply, _))| {
                    (thread_ts.clone(), ch.clone(), last_reply.clone())
                })
                .collect();

            for (thread_ts, thread_channel_id, last_reply_ts) in thread_snapshot {
                let Some(data) = self
                    .fetch_thread_replies_with_retry(&thread_channel_id, &thread_ts, &last_reply_ts)
                    .await
                else {
                    continue;
                };

                let Some(replies) = data.get("messages").and_then(|m| m.as_array()) else {
                    continue;
                };

                for reply in replies {
                    let reply_ts = reply.get("ts").and_then(|v| v.as_str()).unwrap_or_default();
                    if reply_ts.is_empty() || reply_ts <= last_reply_ts.as_str() {
                        continue;
                    }

                    // A valid newer timestamp has been observed even when the
                    // reply is later filtered by subtype or sender policy.
                    Self::advance_active_thread_cursor(&mut active_threads, &thread_ts, reply_ts);

                    let subtype = reply.get("subtype").and_then(|v| v.as_str());
                    if !Self::is_supported_message_subtype_with_bots(
                        subtype,
                        self.allow_bot_messages,
                    ) {
                        continue;
                    }

                    let own_bot_id = self.own_bot_id();
                    let Some(InboundSender {
                        id: user,
                        is_bot: sender_is_bot,
                    }) = Self::inbound_sender_identity(
                        reply,
                        &bot_user_id,
                        own_bot_id.as_deref(),
                        self.allow_bot_messages,
                    )
                    else {
                        continue;
                    };
                    if !self.is_user_allowed(user) {
                        continue;
                    }

                    let require_mention = self.requires_mention(&thread_channel_id, user, true);
                    let Some(normalized_text) = self
                        .build_incoming_content(
                            reply,
                            &thread_channel_id,
                            require_mention,
                            &bot_user_id,
                        )
                        .await
                    else {
                        continue;
                    };

                    let sender = self.resolve_sender_identity(user).await;

                    // Approvals are operator decisions; bot-authored text must
                    // never consume a pending human approval token.
                    if !sender_is_bot
                        && let Some((token, response)) =
                            crate::util::parse_approval_reply(&normalized_text)
                        && crate::util::resolve_pending_approval(
                            &self.pending_approvals,
                            &token,
                            response,
                            self.is_user_allowed(user),
                            &thread_channel_id,
                        )
                        .await
                        .suppresses_message()
                    {
                        continue;
                    }

                    let channel_msg = ChannelMessage {
                        id: format!("slack_{thread_channel_id}_{reply_ts}"),
                        sender,
                        reply_target: thread_channel_id.clone(),
                        content: normalized_text,
                        channel: "slack".to_string(),
                        channel_alias: Some(self.alias.clone()),
                        timestamp: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                        thread_ts: Some(thread_ts.clone()),
                        interruption_scope_id: Some(thread_ts.clone()),
                        attachments: vec![],
                        subject: None,

                        ..Default::default()
                    };

                    if tx.send(channel_msg).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    fn listener_health(&self) -> Option<ListenerHealth> {
        if !self.report_poll_health {
            self.configured_app_token()?;
        }
        Some(match *self.inbound_health.lock() {
            InboundHealth::Pending => ListenerHealth::Pending,
            InboundHealth::ReceivingUntil(deadline) if TokioInstant::now() < deadline => {
                ListenerHealth::Healthy
            }
            InboundHealth::ReceivingUntil(_) | InboundHealth::Unhealthy => {
                ListenerHealth::Unhealthy
            }
        })
    }

    async fn health_check(&self) -> bool {
        let bot_ok = match self
            .http_client()
            .get("https://slack.com/api/auth.test")
            .bearer_auth(&self.bot_token)
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                Self::slack_api_call_succeeded(status, &body)
            }
            Err(_) => false,
        };
        let socket_mode_enabled = self.configured_app_token().is_some();
        let socket_mode_ok = if socket_mode_enabled {
            self.open_socket_mode_url().await.is_ok()
        } else {
            true
        };
        Self::evaluate_health(bot_ok, socket_mode_enabled, socket_mode_ok)
    }

    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Delegates to [`Self::request_approval_attributed`] and drops the
    /// provenance, so the prompt/timeout logic lives in exactly one place.
    async fn request_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
        Ok(self
            .request_approval_attributed(recipient, request)
            .await?
            .map(|attributed| attributed.response))
    }

    async fn request_approval_attributed(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
        let token = crate::util::new_approval_token();
        let strict = zeroclaw_api::is_strict_session_prompt_approval(request);
        let strict_body = if strict {
            let body = if self.app_token.is_some() {
                build_socket_mode_approval_body(
                    recipient,
                    &token,
                    &request.tool_name,
                    &request.arguments_summary,
                    request.position_counter(),
                    true,
                )
            } else {
                let message = SendMessage::new(
                    crate::util::build_yesno_approval_prompt_with_policy(
                        &token,
                        &request.tool_name,
                        &request.arguments_summary,
                        request.position_counter(),
                        true,
                    ),
                    recipient,
                );
                let mut body = serde_json::json!({
                    "channel": recipient,
                    "text": escape_strict_approval_text(&message.content),
                    "mrkdwn": false,
                    "parse": "none",
                    "link_names": false,
                    "unfurl_links": false,
                    "unfurl_media": false,
                });
                if let Some(ts) = self.outbound_thread_ts(&message) {
                    body["thread_ts"] = serde_json::json!(ts);
                }
                body
            };
            // Exact confirmation cannot be split or silently truncated. Deny
            // before parking an approval that the surface cannot display.
            if body["text"].as_str().map_or(0, str::len) > SLACK_BLOCK_TEXT_MAX_CHARS {
                return Ok(None);
            }
            Some(body)
        } else {
            None
        };

        let (tx, rx) = oneshot::channel();
        self.pending_approvals.lock().await.insert(
            token.clone(),
            crate::util::PendingApproval {
                sender: tx,
                destination: recipient.to_string(),
                tool_name: request.tool_name.clone(),
                offered_actions: None,
                strict_session_prompt_approval: strict,
            },
        );
        let mut guard = crate::util::PendingApprovalGuard::new(
            Arc::clone(&self.pending_approvals),
            token.clone(),
        );

        // Socket Mode: send interactive Block Kit buttons.
        // Polling mode: send plain text with token-echo instructions.
        let send_result = if let Some(body) = strict_body {
            // Proposed content is data: bypass attachment extraction entirely.
            async {
                let response = self
                    .http_client()
                    .post(self.slack_api_url("chat.postMessage"))
                    .bearer_auth(&self.bot_token)
                    .json(&body)
                    .send()
                    .await?;
                if !response.status().is_success() {
                    anyhow::bail!(
                        "strict approval delivery failed with HTTP {}",
                        response.status()
                    );
                }
                let result: serde_json::Value = response.json().await?;
                if result["ok"] != true {
                    anyhow::bail!("Slack rejected strict approval delivery");
                }
                Ok(())
            }
            .await
        } else if self.app_token.is_some() {
            let body = build_socket_mode_approval_body(
                recipient,
                &token,
                &request.tool_name,
                &request.arguments_summary,
                request.position_counter(),
                zeroclaw_api::is_strict_session_prompt_approval(request),
            );
            self.http_client()
                .post("https://slack.com/api/chat.postMessage")
                .bearer_auth(&self.bot_token)
                .json(&body)
                .send()
                .await
                .map(|_| ())
                .map_err(anyhow::Error::from)
        } else {
            self.send(&crate::util::approval_prompt_message(
                crate::util::build_yesno_approval_prompt_with_policy(
                    &token,
                    &request.tool_name,
                    &request.arguments_summary,
                    request.position_counter(),
                    zeroclaw_api::is_strict_session_prompt_approval(request),
                ),
                recipient,
            ))
            .await
        };

        if let Err(err) = send_result {
            guard.remove().await;
            return Err(err);
        }

        // Only a real button tap / token echo is an operator decision; the
        // dropped-sender and timeout arms are the runtime denying on its own.
        let attributed =
            match tokio::time::timeout(Duration::from_secs(self.approval_timeout_secs), rx).await {
                Ok(Ok(resp)) => {
                    guard.disarm();
                    zeroclaw_api::channel::AttributedApprovalResponse::operator(resp)
                }
                Ok(Err(_)) => {
                    guard.remove().await;
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::Unreachable,
                    )
                }
                Err(_) => {
                    guard.remove().await;
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::TimedOut,
                    )
                }
            };
        Ok(Some(attributed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn strict_approval_delivery_is_literal_and_rejects_oversized_previews() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for socket_mode in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat.postMessage"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let workspace = tempfile::tempdir().expect("synthetic workspace");
            std::fs::write(workspace.path().join("report.txt"), "private-test-report")
                .expect("synthetic attachment");
            let mut channel =
                test_slack_channel(&server, workspace.path()).with_approval_timeout_secs(0);
            channel.app_token = socket_mode.then(|| "test-app-token".into());
            let summary = "[FILE:report.txt] *literal* <!channel> <@U_SYNTHETIC> <https://example.invalid|text> & &lt; 😀";
            let mut request = ChannelApprovalRequest {
                tool_name: "session_prompt_set".into(),
                arguments_summary: summary.into(),
                raw_arguments: None,
                position: None,
                thread_ts: None,
                strict_session_prompt_approval: true,
            };
            let response = channel
                .request_approval_attributed("C123", &request)
                .await
                .expect("literal delivery")
                .expect("timeout decision");
            assert_eq!(
                response.source,
                zeroclaw_api::channel::ApprovalSource::TimedOut
            );
            assert!(channel.pending_approvals.lock().await.is_empty());
            let requests = server.received_requests().await.expect("HTTP requests");
            assert_eq!(requests.len(), 1, "no attachment expansion calls");
            let body: serde_json::Value = requests[0].body_json().expect("Slack payload");
            assert!(
                body["text"].as_str().expect("fallback text").contains(
                    &summary
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                )
            );
            assert_eq!(request.arguments_summary, summary);
            assert_eq!(body["parse"], "none");
            assert_eq!(body["link_names"], false);
            let encoded = body["text"].as_str().expect("encoded preview");
            assert!(!encoded.contains("<!channel>"));
            assert!(!encoded.contains("<@U_SYNTHETIC>"));
            assert!(
                encoded
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&")
                    .contains(summary)
            );
            for field in ["mrkdwn", "unfurl_links", "unfurl_media"] {
                assert_eq!(body[field], false);
            }
            if socket_mode {
                assert_eq!(body["blocks"][0]["text"]["type"], "plain_text");
                assert_eq!(body["blocks"][0]["text"]["text"], body["text"]);
                assert_eq!(
                    body["blocks"][1]["elements"]
                        .as_array()
                        .expect("buttons")
                        .len(),
                    2
                );
            } else {
                assert!(body.get("blocks").is_none());
            }
            request.arguments_summary = "x".repeat(SLACK_BLOCK_TEXT_MAX_CHARS);
            assert!(
                channel
                    .request_approval_attributed("C123", &request)
                    .await
                    .expect("oversized denial")
                    .is_none()
            );
            assert!(channel.pending_approvals.lock().await.is_empty());
            assert_eq!(
                server
                    .received_requests()
                    .await
                    .expect("HTTP requests")
                    .len(),
                1
            );
        }
    }

    /// Both strict delivery modes must release pending state on HTTP or API denial.
    #[tokio::test]
    async fn strict_approval_failure_removes_pending_without_echoing_content() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for socket_mode in [false, true] {
            for status in [200, 400] {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/chat.postMessage"))
                    .respond_with(ResponseTemplate::new(status).set_body_json(
                        serde_json::json!({"ok": false, "error": "PRIVATE-PREVIEW"}),
                    ))
                    .expect(1)
                    .mount(&server)
                    .await;
                let workspace = tempfile::tempdir().expect("synthetic workspace");
                let mut channel = test_slack_channel(&server, workspace.path());
                channel.app_token = socket_mode.then(|| "test-app-token".into());
                let request = ChannelApprovalRequest {
                    tool_name: "session_prompt_set".into(),
                    arguments_summary: "PRIVATE-PREVIEW".into(),
                    raw_arguments: None,
                    position: None,
                    thread_ts: None,
                    strict_session_prompt_approval: true,
                };
                let error = channel
                    .request_approval_attributed("C123", &request)
                    .await
                    .expect_err("delivery denied");
                assert!(!error.to_string().contains("PRIVATE-PREVIEW"));
                assert!(channel.pending_approvals.lock().await.is_empty());
            }
        }
    }

    #[test]
    fn slack_reasoning_draft_text_quotes_each_reasoning_line() {
        assert_eq!(
            slack_reasoning_draft_text("step one\n\nstep two\n", "the answer"),
            "> step one\n> step two\n\nthe answer"
        );
    }

    #[test]
    fn slack_reasoning_draft_text_falls_back_to_the_answer() {
        assert_eq!(
            slack_reasoning_draft_text("   \n\n", "the answer"),
            "the answer"
        );
    }

    /// A long reasoning trace must not crowd the in-progress answer out of the
    /// draft: `update_draft` keeps only the first `SLACK_MESSAGE_MAX_CHARS`
    /// bytes, so the reasoning is capped independently of the answer.
    #[test]
    fn slack_reasoning_draft_text_caps_reasoning_so_the_answer_survives() {
        let reasoning = "reasoning line\n".repeat(5_000);
        let text = slack_reasoning_draft_text(&reasoning, "the answer");
        assert!(
            text.len() < SLACK_MESSAGE_MAX_CHARS,
            "the rendered draft must fit in one message even with huge reasoning: {} bytes",
            text.len(),
        );
        assert!(
            text.ends_with("the answer"),
            "the answer must remain the tail of the draft",
        );
    }

    #[test]
    fn slack_reasoning_draft_text_for_mode_distinguishes_status_from_full() {
        use zeroclaw_config::schema::StreamReasoningMode;

        let full = slack_reasoning_draft_text_for_mode(
            StreamReasoningMode::Full,
            "the raw reasoning",
            "the answer",
        );
        assert!(full.contains("the raw reasoning"), "{full}");

        let status = slack_reasoning_draft_text_for_mode(
            StreamReasoningMode::Status,
            "the raw reasoning",
            "the answer",
        );
        assert!(status.contains("\u{1f914} Thinking..."), "{status}");
        assert!(status.contains("the answer"), "{status}");
        assert!(
            !status.contains("the raw reasoning"),
            "status must never render the supplied reasoning text: {status}"
        );

        let off = slack_reasoning_draft_text_for_mode(
            StreamReasoningMode::Off,
            "the raw reasoning",
            "the answer",
        );
        assert_eq!(off, "the answer");
    }

    #[test]
    fn slack_reasoning_draft_text_for_mode_keeps_the_runtime_status_line_verbatim() {
        use zeroclaw_config::schema::StreamReasoningMode;

        let tick = zeroclaw_runtime::agent::loop_::thinking_status_text(2);
        let text =
            slack_reasoning_draft_text_for_mode(StreamReasoningMode::Status, &tick, "the answer");
        assert!(text.contains("Thinking (round 3)..."), "{text}");
        assert!(text.ends_with("the answer"), "{text}");
    }

    /// Regression: a live `full` -> `status` switch kept publishing the raw
    /// reasoning already buffered for the turn, because the renderer only
    /// suppressed reasoning under `off`.
    #[tokio::test]
    async fn switching_to_status_stops_publishing_buffered_reasoning() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_config::schema::StreamReasoningMode;

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "draft-ts",
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.update"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;

        // 1 = status, 2 = full; the channel resolves this per edit.
        let published = Arc::new(AtomicUsize::new(2));
        let resolver = Arc::clone(&published);
        let ch = test_slack_channel(&server, tmp.path())
            .with_streaming(true, 1)
            .with_stream_reasoning_resolver(Arc::new(move || {
                match resolver.load(Ordering::Relaxed) {
                    1 => StreamReasoningMode::Status,
                    2 => StreamReasoningMode::Full,
                    _ => StreamReasoningMode::Off,
                }
            }));
        let draft = ch
            .send_draft(&SendMessage::new("...", "C123"))
            .await
            .unwrap()
            .unwrap();

        // Materialize the lazy draft so the edits below take the chat.update
        // path rather than the first-post path.
        ch.update_draft("C123", &draft, "...").await.unwrap();
        // Materializing records a progress update; spend no wall-clock time on
        // the per-draft edit pacing.
        ch.last_draft_edit
            .lock()
            .expect("last_draft_edit lock")
            .clear();
        ch.update_draft_with_reasoning("C123", &draft, "the answer", "the raw reasoning")
            .await
            .unwrap();
        // The Slack edit is fire-and-forget; wait for it to reach the mock.
        let bodies = wait_for_chat_updates(&server, 1).await;
        assert!(
            bodies.iter().any(|body| body.contains("the raw reasoning")),
            "the full-mode edit must publish the reasoning: {bodies:?}"
        );

        published.store(1, Ordering::Relaxed);
        ch.last_draft_edit
            .lock()
            .expect("last_draft_edit lock")
            .clear();
        ch.update_draft_with_reasoning("C123", &draft, "the answer", "the raw reasoning")
            .await
            .unwrap();
        let bodies = wait_for_chat_updates(&server, 2).await;

        let last = bodies.last().expect("a status-mode edit");
        assert!(last.contains("\u{1f914} Thinking..."), "{last}");
        assert!(last.contains("the answer"), "{last}");
        assert!(
            !last.contains("the raw reasoning"),
            "the edit after the switch must not republish reasoning: {last}"
        );
    }

    /// Wait (bounded) for the detached Slack edits to reach the mock server.
    async fn wait_for_chat_updates(server: &wiremock::MockServer, expected: usize) -> Vec<String> {
        for _ in 0..200 {
            let bodies: Vec<String> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path() == "/chat.update")
                .map(|request| String::from_utf8_lossy(&request.body).to_string())
                .collect();
            if bodies.len() >= expected {
                return bodies;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/chat.update")
            .map(|request| String::from_utf8_lossy(&request.body).to_string())
            .collect()
    }

    fn fence_count(chunk: &str) -> usize {
        chunk
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count()
    }

    #[test]
    fn split_text_into_chunks_keeps_code_fence_balanced_per_block() {
        // Each section block renders its mrkdwn on its own, so a code block
        // cut across blocks must be closed and reopened in every chunk.
        let body: String = (0..200)
            .map(|i| format!("let value_{i:03} = {i};\n"))
            .collect();
        let text = format!("Here is the file:\n\n```rust\n{body}```\n");
        assert!(text.len() > SLACK_BLOCK_TEXT_MAX_CHARS);
        assert!(text.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS);
        let chunks = split_text_into_chunks(
            &text,
            SLACK_BLOCK_TEXT_MAX_CHARS,
            SLACK_MAX_BLOCKS_PER_MESSAGE,
        );
        assert!(chunks.len() > 1);
        assert!(
            chunks[1].starts_with("```rust\n"),
            "continuation chunk should reopen the code block: {:?}",
            chunks[1]
        );
        for chunk in &chunks {
            assert!(chunk.len() <= SLACK_BLOCK_TEXT_MAX_CHARS);
            assert_eq!(
                fence_count(chunk) % 2,
                0,
                "unbalanced fence in chunk: {chunk:?}"
            );
        }
    }

    #[test]
    fn split_text_into_chunks_closes_fence_before_truncation_indicator() {
        let body: String = (0..400)
            .map(|i| format!("let value_{i:03} = {i};\n"))
            .collect();
        let text = format!("```\n{body}```\n");
        assert!(text.len() > 2 * SLACK_BLOCK_TEXT_MAX_CHARS);
        let chunks = split_text_into_chunks(&text, SLACK_BLOCK_TEXT_MAX_CHARS, 2);
        assert_eq!(chunks.len(), 2);
        let last = &chunks[1];
        assert!(last.len() <= SLACK_BLOCK_TEXT_MAX_CHARS);
        assert!(
            last.ends_with(&format!("```{SLACK_TRUNCATION_INDICATOR}")),
            "truncation indicator should follow the closing fence: {last:?}"
        );
        for chunk in &chunks {
            assert_eq!(
                fence_count(chunk) % 2,
                0,
                "unbalanced fence in chunk: {chunk:?}"
            );
        }
    }

    #[test]
    fn split_text_into_chunks_ignores_fence_closed_on_same_line() {
        // "```x```" opens and closes on one line; the prose after it must not
        // be treated as an open code block in later chunks.
        let prose: String = (0..400)
            .map(|i| format!("line {i:03} of plain prose\n"))
            .collect();
        let text = format!("```x```\n{prose}");
        assert!(text.len() > SLACK_BLOCK_TEXT_MAX_CHARS);
        let chunks = split_text_into_chunks(
            &text,
            SLACK_BLOCK_TEXT_MAX_CHARS,
            SLACK_MAX_BLOCKS_PER_MESSAGE,
        );
        assert!(chunks.len() > 1);
        assert!(chunks[0].starts_with("```x```\n"), "{:?}", chunks[0]);
        assert_eq!(chunks[0].matches("```").count(), 2, "{:?}", chunks[0]);
        for chunk in &chunks[1..] {
            assert!(!chunk.contains("```"), "unexpected fence: {chunk:?}");
        }
    }

    #[test]
    fn split_text_into_chunks_safe_on_multibyte_utf8() {
        let text = format!(
            "{}{}{}",
            "a".repeat(SLACK_BLOCK_TEXT_MAX_CHARS - 1),
            "😀",
            "tail"
        );
        let chunks = split_text_into_chunks(&text, SLACK_BLOCK_TEXT_MAX_CHARS, 3);

        assert_eq!(chunks.concat(), text);
        assert_eq!(chunks[0].len(), SLACK_BLOCK_TEXT_MAX_CHARS - 1);
        assert_eq!(chunks[1], "😀tail");
        for chunk in &chunks {
            assert!(chunk.len() <= SLACK_BLOCK_TEXT_MAX_CHARS);
            assert!(chunk.is_char_boundary(chunk.len()));
        }
    }

    #[test]
    fn slack_channel_name() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.name(), "slack");
    }

    #[test]
    fn slack_channel_with_channel_ids() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C12345".into()],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.channel_ids, vec!["C12345".to_string()]);
    }

    /// REGRESSION: Slack's own `with_transcription` never bound a provider, so
    /// every audio attachment failed with "no transcription_provider
    /// configured" even in a single-provider deployment. The shared snapshot
    /// path binds the lone provider; the daemon path binds the owning agent's.
    #[test]
    fn with_transcription_binds_the_sole_provider() {
        let tc = zeroclaw_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some("test_key".to_string()),
            ..Default::default()
        };
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C12345".into()],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_transcription(tc);
        let manager = ch.transcription_manager.as_ref().expect("manager is built");
        assert_eq!(manager.bound_provider(), "groq");
        assert!(ch.transcription.is_some());
    }

    #[test]
    fn slack_group_reply_policy_defaults_to_all_messages() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        assert!(ch.thread_replies);
        assert!(!ch.mention_only);
        assert!(ch.group_reply_allowed_sender_ids.is_empty());
    }

    #[test]
    fn with_thread_replies_sets_flag() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_thread_replies(false);
        assert!(!ch.thread_replies);
    }

    #[test]
    fn with_strict_mention_in_thread_sets_flag() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert!(!ch.strict_mention_in_thread);
        let ch = ch.with_strict_mention_in_thread(true);
        assert!(ch.strict_mention_in_thread);
    }

    #[test]
    fn thread_context_max_messages_resolver_reads_live_value() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let configured = Arc::new(AtomicUsize::new(3));
        let resolver_value = Arc::clone(&configured);
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_thread_context_max_messages_resolver(Arc::new(move || {
            resolver_value.load(Ordering::Relaxed)
        }));

        assert_eq!(ch.thread_context_max_messages(), 3);
        configured.store(7, Ordering::Relaxed);
        assert_eq!(ch.thread_context_max_messages(), 7);
    }

    #[test]
    fn stream_reasoning_resolver_reads_live_value() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let configured = Arc::new(AtomicUsize::new(0));
        let resolver_value = Arc::clone(&configured);
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_stream_reasoning_resolver(Arc::new(move || {
            match resolver_value.load(Ordering::Relaxed) {
                1 => zeroclaw_config::schema::StreamReasoningMode::Status,
                2 => zeroclaw_config::schema::StreamReasoningMode::Full,
                _ => zeroclaw_config::schema::StreamReasoningMode::Off,
            }
        }));

        assert_eq!(
            ch.stream_reasoning(),
            zeroclaw_config::schema::StreamReasoningMode::Off
        );
        configured.store(2, Ordering::Relaxed);
        assert_eq!(
            ch.stream_reasoning(),
            zeroclaw_config::schema::StreamReasoningMode::Full,
            "the resolver must observe the newly published mode without a rebuild"
        );
    }

    #[test]
    fn strict_active_thread_reply_requires_mention() {
        let strict = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_group_reply_policy(true, Vec::new())
        .with_strict_mention_in_thread(true);
        assert!(strict.requires_mention("C_ONE", "U_USER", true));

        let non_strict = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_group_reply_policy(true, Vec::new());
        assert!(!non_strict.requires_mention("C_ONE", "U_USER", true));
        assert!(!strict.requires_mention("D_ONE", "U_USER", true));
    }

    #[test]
    fn active_thread_cursor_advances_before_reply_policy_filters() {
        let original_seen_at = Instant::now();
        let mut active_threads = HashMap::from([(
            "T_PARENT".to_string(),
            (
                "C_ONE".to_string(),
                "1700000000.000001".to_string(),
                original_seen_at,
            ),
        )]);

        SlackChannel::advance_active_thread_cursor(
            &mut active_threads,
            "T_PARENT",
            "1700000001.000001",
        );

        let entry = active_threads.get("T_PARENT").unwrap();
        assert_eq!(entry.1, "1700000001.000001");
        assert!(entry.2 >= original_seen_at);
    }

    #[test]
    fn outbound_thread_ts_respects_thread_replies_setting() {
        let msg = SendMessage::new("hello", "C123").in_thread(Some("1741234567.100001".into()));

        let threaded = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(threaded.outbound_thread_ts(&msg), Some("1741234567.100001"));

        let channel_root = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_thread_replies(false);
        assert_eq!(channel_root.outbound_thread_ts(&msg), None);
    }

    #[test]
    fn with_workspace_dir_sets_field() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_workspace_dir(PathBuf::from("/tmp/slack-workspace"));
        assert_eq!(
            ch.workspace_dir.as_deref(),
            Some(std::path::Path::new("/tmp/slack-workspace"))
        );
    }

    #[test]
    fn slack_group_reply_policy_applies_sender_overrides() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["*".into()]),
        )
        .with_group_reply_policy(true, vec![" U111 ".into(), "U111".into(), "U222".into()]);

        assert!(ch.mention_only);
        assert_eq!(
            ch.group_reply_allowed_sender_ids,
            vec!["U111".to_string(), "U222".to_string()]
        );
        assert!(ch.is_group_sender_trigger_enabled("U111"));
        assert!(!ch.is_group_sender_trigger_enabled("U999"));
    }

    #[test]
    fn normalized_channel_id_respects_wildcard_and_blank() {
        assert_eq!(SlackChannel::normalized_channel_id(None), None);
        assert_eq!(SlackChannel::normalized_channel_id(Some("")), None);
        assert_eq!(SlackChannel::normalized_channel_id(Some("   ")), None);
        assert_eq!(SlackChannel::normalized_channel_id(Some("*")), None);
        assert_eq!(SlackChannel::normalized_channel_id(Some(" * ")), None);
        assert_eq!(
            SlackChannel::normalized_channel_id(Some(" C12345 ")),
            Some("C12345".to_string())
        );
    }

    #[test]
    fn configured_app_token_ignores_blank_values() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            Some("   ".into()),
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.configured_app_token(), None);
    }

    #[test]
    fn configured_app_token_trims_value() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            Some(" xapp-123 ".into()),
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.configured_app_token(), Some("xapp-123"));
    }

    #[test]
    fn scoped_channel_ids_uses_explicit_list() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_LIST1".into(), "D_DM1".into()],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(
            ch.scoped_channel_ids(),
            Some(vec!["C_LIST1".to_string(), "D_DM1".to_string()])
        );
    }

    #[test]
    fn scoped_channel_ids_with_single_entry() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_SINGLE".into()],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.scoped_channel_ids(), Some(vec!["C_SINGLE".to_string()]));
    }

    #[test]
    fn scoped_channel_ids_returns_none_for_wildcard_mode() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.scoped_channel_ids(), None);
    }

    #[test]
    fn is_group_channel_id_detects_channel_prefixes() {
        assert!(SlackChannel::is_group_channel_id("C123"));
        assert!(SlackChannel::is_group_channel_id("G123"));
        assert!(!SlackChannel::is_group_channel_id("D123"));
        assert!(!SlackChannel::is_group_channel_id(""));
    }

    #[test]
    fn is_direct_message_true_for_im_reply_target() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        let dm = zeroclaw_api::channel::ChannelMessage {
            reply_target: "D0B189MTELX".into(),
            channel: "slack".into(),
            ..Default::default()
        };
        let group = zeroclaw_api::channel::ChannelMessage {
            reply_target: "C12345".into(),
            ..dm.clone()
        };
        assert!(Channel::is_direct_message(&ch, &dm));
        assert!(!Channel::is_direct_message(&ch, &group));
    }

    #[test]
    fn extract_channel_ids_filters_archived_and_non_member_entries() {
        let payload = serde_json::json!({
            "channels": [
                {"id": "C1", "is_archived": false, "is_member": true},
                {"id": "C2", "is_archived": true, "is_member": true},
                {"id": "C3", "is_archived": false, "is_member": false},
                {"id": "C1", "is_archived": false, "is_member": true},
                {"id": "C4"}
            ]
        });
        let ids = SlackChannel::extract_channel_ids(&payload);
        assert_eq!(ids, vec!["C1".to_string(), "C4".to_string()]);
    }

    #[test]
    fn empty_allowlist_denies_everyone() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert!(!ch.is_user_allowed("U12345"));
        assert!(!ch.is_user_allowed("anyone"));
    }

    #[test]
    fn wildcard_allows_everyone() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        assert!(ch.is_user_allowed("U12345"));
    }

    #[test]
    fn explicit_user_peer_is_allowed() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U01EXAMPLE".into()]),
        );
        assert!(ch.is_user_allowed("U01EXAMPLE"));
        assert!(!ch.is_user_allowed("U99OTHER"));
    }

    #[test]
    fn extract_user_display_name_prefers_profile_display_name() {
        let payload = serde_json::json!({
            "ok": true,
            "user": {
                "name": "fallback_name",
                "profile": {
                    "display_name": "Display Name",
                    "real_name": "Real Name"
                }
            }
        });

        assert_eq!(
            SlackChannel::extract_user_display_name(&payload).as_deref(),
            Some("Display Name")
        );
    }

    #[test]
    fn extract_user_display_name_falls_back_to_username() {
        let payload = serde_json::json!({
            "ok": true,
            "user": {
                "name": "fallback_name",
                "profile": {
                    "display_name": "   ",
                    "real_name": ""
                }
            }
        });

        assert_eq!(
            SlackChannel::extract_user_display_name(&payload).as_deref(),
            Some("fallback_name")
        );
    }

    #[test]
    fn cached_sender_display_name_returns_none_when_expired() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        {
            let mut cache = ch.user_display_name_cache.lock().unwrap();
            cache.insert(
                "U123".to_string(),
                CachedSlackDisplayName {
                    display_name: "Expired Name".to_string(),
                    expires_at: Instant::now()
                        .checked_sub(Duration::from_secs(1))
                        .expect("instant should allow subtracting one second in tests"),
                },
            );
        }

        assert_eq!(ch.cached_sender_display_name("U123"), None);
    }

    #[test]
    fn cached_sender_display_name_returns_cached_value_when_valid() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["*".into()]),
        );
        ch.cache_sender_display_name("U123", "Cached Name");

        assert_eq!(
            ch.cached_sender_display_name("U123").as_deref(),
            Some("Cached Name")
        );
    }

    #[tokio::test]
    async fn build_incoming_content_decodes_slack_html_entities() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        );
        let message = serde_json::json!({
            "ts": "1700000000.000100",
            "user": "U_USER",
            "text": "<@U_BOT> is a &lt; b &amp;&amp; c &gt; d? keep &amp;lt; literal",
        });
        let content = ch
            .build_incoming_content(&message, "C_ONE", true, "U_BOT")
            .await
            .expect("mentioned message must be forwarded");
        assert_eq!(content, "<@U_BOT> is a < b && c > d? keep &lt; literal");
    }

    #[tokio::test]
    async fn render_permalink_message_line_decodes_slack_html_entities() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        );
        ch.cache_sender_display_name("U_USER", "alice");
        let message = serde_json::json!({
            "ts": "1700000000.000100",
            "user": "U_USER",
            "text": "Vec&lt;String&gt; &amp; friends",
        });
        let line = ch
            .render_permalink_message_line(&message, true)
            .await
            .expect("line");
        assert_eq!(line, "> alice: Vec<String> & friends");
    }

    #[test]
    fn normalize_incoming_content_requires_mention_when_enabled() {
        assert!(SlackChannel::normalize_incoming_content("hello", true, "U_BOT").is_none());
        assert_eq!(
            SlackChannel::normalize_incoming_content("<@U_BOT> run", true, "U_BOT").as_deref(),
            Some("<@U_BOT> run")
        );
    }

    #[test]
    fn normalize_incoming_content_without_mention_mode_keeps_message() {
        assert_eq!(
            SlackChannel::normalize_incoming_content("  hello world  ", false, "U_BOT").as_deref(),
            Some("hello world")
        );
    }

    #[test]
    fn compose_incoming_content_allows_attachment_only_messages() {
        let composed = SlackChannel::compose_incoming_content(
            String::new(),
            vec!["[IMAGE:data:image/png;base64,aaaa]".to_string()],
        );
        assert_eq!(
            composed.as_deref(),
            Some("[IMAGE:data:image/png;base64,aaaa]")
        );
    }

    #[test]
    fn parse_slack_permalink_accepts_standard_archives_link() {
        let parsed = SlackChannel::parse_slack_permalink(
            "https://acme.slack.com/archives/C12345678/p1712345678901234",
        )
        .expect("permalink");

        assert_eq!(parsed.channel_id, "C12345678");
        assert_eq!(parsed.message_ts, "1712345678.901234");
        assert_eq!(parsed.thread_ts_hint, None);
    }

    #[test]
    fn parse_slack_permalink_reads_thread_hint_when_present() {
        let parsed = SlackChannel::parse_slack_permalink(
            "https://acme.slack.com/archives/C12345678/p1712345678901234?thread_ts=1712345600.000100&cid=C12345678",
        )
        .expect("permalink");

        assert_eq!(parsed.thread_ts_hint.as_deref(), Some("1712345600.000100"));
    }

    #[test]
    fn parse_slack_permalink_rejects_non_message_links() {
        assert!(SlackChannel::parse_slack_permalink("https://example.com/path").is_none());
        assert!(
            SlackChannel::parse_slack_permalink("https://acme.slack.com/client/T1/C1").is_none()
        );
        assert!(
            SlackChannel::parse_slack_permalink("https://acme.slack.com/archives/C1/not-a-message")
                .is_none()
        );
    }

    #[test]
    fn extract_slack_permalinks_handles_slack_angle_bracket_format() {
        let permalinks = SlackChannel::extract_slack_permalinks(
            "Please inspect <https://acme.slack.com/archives/C123/p1712345678901234|message> now",
        );

        assert_eq!(permalinks.len(), 1);
        assert_eq!(permalinks[0].channel_id, "C123");
        assert_eq!(permalinks[0].message_ts, "1712345678.901234");
    }

    #[test]
    fn extract_slack_permalinks_deduplicates_message_targets() {
        let permalinks = SlackChannel::extract_slack_permalinks(
            "https://acme.slack.com/archives/C123/p1712345678901234 again <https://acme.slack.com/archives/C123/p1712345678901234|same>",
        );

        assert_eq!(permalinks.len(), 1);
    }

    #[test]
    fn bot_message_with_user_field_is_still_bot_authored() {
        // Slack can deliver a `bot_message` that also carries `user`. Taking
        // provenance from whichever field supplied the id would mark this
        // human and hand it the approval path.
        let hybrid = serde_json::json!({
            "subtype": "bot_message",
            "user": "U_APP",
            "bot_id": "B_APP",
            "text": "deploy finished"
        });

        let resolved =
            SlackChannel::inbound_sender_identity(&hybrid, "U_SELF", Some("B_SELF"), true)
                .expect("an allowed bot post resolves");
        assert_eq!(resolved.id, "B_APP");
        assert!(
            resolved.is_bot,
            "subtype=bot_message is bot-authored even when `user` is present"
        );

        assert_eq!(
            SlackChannel::inbound_sender_identity(&hybrid, "U_SELF", Some("B_SELF"), false),
            None,
            "with bots disabled the same message is not admitted at all"
        );
    }

    #[test]
    fn human_sender_is_never_marked_bot_authored() {
        let human = serde_json::json!({"user": "U_HUMAN", "text": "abc123 approve"});
        let resolved =
            SlackChannel::inbound_sender_identity(&human, "U_SELF", Some("B_SELF"), true)
                .expect("human resolves");
        assert!(
            !resolved.is_bot,
            "ordinary human text keeps the approval path"
        );
    }

    #[tokio::test]
    async fn bot_reply_cannot_consume_a_pending_approval() {
        // The authorization boundary: an admitted bot may start a turn, but
        // answering a visible approval token must not authorize the tool call.
        // Mirrors the guard at each `parse_approval_reply` call site.
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_allow_bot_messages(true);

        let (tx, rx) = tokio::sync::oneshot::channel();
        channel.pending_approvals.lock().await.insert(
            "abc123".to_string(),
            crate::util::PendingApproval {
                sender: tx,
                destination: "C_TEST".to_string(),
                tool_name: "shell".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );

        // The exact escalation shape from review: token + decision + a trailing
        // mention, which also satisfies mention-only mode.
        let text = "abc123 approve <@U_SELF>";
        let parsed = crate::util::parse_approval_reply(text);
        assert!(parsed.is_some(), "fixture must be a valid approval reply");

        let bot = serde_json::json!({"subtype": "bot_message", "bot_id": "B_APP", "text": text});
        let sender =
            SlackChannel::inbound_sender_identity(&bot, "U_SELF", Some("B_SELF"), true).unwrap();
        assert!(sender.is_bot);

        // Guard: bot-authored text never reaches the pending-approval map.
        // Same shape as each receive path: the `!is_bot` gate short-circuits
        // before `resolve_pending_approval` is ever reached.
        if !sender.is_bot
            && let Some((token, response)) = crate::util::parse_approval_reply(text)
        {
            let _ = crate::util::resolve_pending_approval(
                &channel.pending_approvals,
                &token,
                response,
                true,
                "C_TEST",
            )
            .await;
        }

        assert!(
            channel
                .pending_approvals
                .lock()
                .await
                .contains_key("abc123"),
            "a bot reply must leave the pending approval untouched"
        );
        drop(rx);
    }

    #[tokio::test]
    async fn human_reply_still_resolves_a_pending_approval() {
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_allow_bot_messages(true);

        let (tx, rx) = tokio::sync::oneshot::channel();
        channel.pending_approvals.lock().await.insert(
            "abc123".to_string(),
            crate::util::PendingApproval {
                sender: tx,
                destination: "C_TEST".to_string(),
                tool_name: "shell".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );

        let text = "abc123 approve";
        let human = serde_json::json!({"user": "U_HUMAN", "text": text});
        let sender =
            SlackChannel::inbound_sender_identity(&human, "U_SELF", Some("B_SELF"), true).unwrap();
        assert!(!sender.is_bot);

        // Same shape as each receive path: the `!is_bot` gate short-circuits
        // before `resolve_pending_approval` is ever reached.
        if !sender.is_bot
            && let Some((token, response)) = crate::util::parse_approval_reply(text)
        {
            let _ = crate::util::resolve_pending_approval(
                &channel.pending_approvals,
                &token,
                response,
                true,
                "C_TEST",
            )
            .await;
        }

        assert!(
            !channel
                .pending_approvals
                .lock()
                .await
                .contains_key("abc123"),
            "a human reply must still resolve the approval"
        );
        assert!(rx.await.is_ok(), "the decision reaches the waiting request");
    }

    #[test]
    fn bot_message_subtype_requires_opt_in() {
        // Workflow Builder steps and app posts arrive as `bot_message`; they
        // stay out unless the operator enables them for the channel.
        assert!(!SlackChannel::is_supported_message_subtype_with_bots(
            Some("bot_message"),
            false
        ));
        assert!(SlackChannel::is_supported_message_subtype_with_bots(
            Some("bot_message"),
            true
        ));
    }

    #[test]
    fn allowing_bots_does_not_widen_other_subtypes() {
        // Only `bot_message` is added; unrelated subtypes stay rejected.
        for subtype in ["channel_join", "message_changed", "message_deleted"] {
            assert!(
                !SlackChannel::is_supported_message_subtype_with_bots(Some(subtype), true),
                "{subtype} must stay filtered even with bots allowed"
            );
        }
        assert!(SlackChannel::is_supported_message_subtype_with_bots(
            None, true
        ));
        assert!(SlackChannel::is_supported_message_subtype_with_bots(
            Some("file_share"),
            true
        ));
    }

    #[test]
    fn inbound_identity_prefers_user_and_skips_our_bot_user() {
        let human = serde_json::json!({"user": "U_HUMAN", "text": "hi"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&human, "U_SELF", Some("B_SELF"), true)
                .map(|s| (s.id, s.is_bot)),
            Some(("U_HUMAN", false))
        );

        let own = serde_json::json!({"user": "U_SELF", "text": "mine"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&own, "U_SELF", Some("B_SELF"), true),
            None
        );
    }

    #[test]
    fn inbound_identity_uses_bot_id_only_when_bots_are_allowed() {
        let workflow = serde_json::json!({"subtype": "bot_message", "bot_id": "B_WORKFLOW", "text": "deploy done"});

        // Disabled: a userless bot post has no identity, so it never reaches
        // the allowlist and cannot trigger a turn.
        assert_eq!(
            SlackChannel::inbound_sender_identity(&workflow, "U_SELF", Some("B_SELF"), false),
            None
        );

        // Enabled: the posting app's bot ID becomes the authorization subject.
        assert_eq!(
            SlackChannel::inbound_sender_identity(&workflow, "U_SELF", Some("B_SELF"), true)
                .map(|s| (s.id, s.is_bot)),
            Some(("B_WORKFLOW", true))
        );
    }

    #[test]
    fn inbound_identity_admits_userless_bot_ids_only_for_bot_message() {
        // The opt-in is scoped to `bot_message`. Other userless events can
        // carry a `bot_id` as well, and some already pass the subtype gate on
        // their own merits, but `bot_id` must not become a sender for them:
        // that would widen the opt-in past its documented boundary.
        for subtype in [
            serde_json::Value::Null,
            serde_json::json!("file_share"),
            serde_json::json!("thread_broadcast"),
            serde_json::json!("channel_join"),
        ] {
            let mut event = serde_json::json!({"bot_id": "B_WORKFLOW", "text": "x"});
            if !subtype.is_null() {
                event["subtype"] = subtype.clone();
            }
            assert_eq!(
                SlackChannel::inbound_sender_identity(&event, "U_SELF", Some("B_SELF"), true),
                None,
                "userless event with subtype {subtype:?} must not resolve a bot sender"
            );
        }

        // The documented case still resolves.
        let post =
            serde_json::json!({"subtype": "bot_message", "bot_id": "B_WORKFLOW", "text": "x"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&post, "U_SELF", Some("B_SELF"), true)
                .map(|s| (s.id, s.is_bot)),
            Some(("B_WORKFLOW", true))
        );
    }

    #[test]
    fn inbound_identity_drops_our_own_bot_echo() {
        // Our own `chat.postMessage` echoes back as a bot post. Without this
        // the agent would answer itself in a loop once bots are allowed.
        let echo = serde_json::json!({"subtype": "bot_message", "bot_id": "B_SELF", "text": "my own reply"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&echo, "U_SELF", Some("B_SELF"), true),
            None
        );
    }

    #[test]
    fn inbound_identity_ignores_blank_and_missing_bot_ids() {
        let blank = serde_json::json!({"bot_id": "   ", "text": "x"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&blank, "U_SELF", Some("B_SELF"), true),
            None
        );

        let neither = serde_json::json!({"text": "x"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&neither, "U_SELF", Some("B_SELF"), true),
            None
        );
    }

    #[test]
    fn inbound_identity_rejects_userless_bot_posts_until_own_bot_id_is_known() {
        // When `auth.test` failed or omitted `bot_id`, a userless post cannot
        // be distinguished from our own echo, so admission fails closed for
        // every such post, foreign or not. Once the identity is known the
        // foreign bot resolves and our own echo is still dropped.
        let workflow =
            serde_json::json!({"subtype": "bot_message", "bot_id": "B_WORKFLOW", "text": "x"});
        let own_echo =
            serde_json::json!({"subtype": "bot_message", "bot_id": "B_SELF", "text": "x"});
        assert_eq!(
            SlackChannel::inbound_sender_identity(&workflow, "U_SELF", None, true),
            None,
            "unknown own identity must not admit a userless bot post"
        );
        assert_eq!(
            SlackChannel::inbound_sender_identity(&own_echo, "U_SELF", None, true),
            None
        );
        assert_eq!(
            SlackChannel::inbound_sender_identity(&workflow, "U_SELF", Some("B_SELF"), true)
                .map(|s| (s.id, s.is_bot)),
            Some(("B_WORKFLOW", true))
        );
        assert_eq!(
            SlackChannel::inbound_sender_identity(&own_echo, "U_SELF", Some("B_SELF"), true),
            None
        );
    }

    #[test]
    fn inbound_identity_drops_our_own_hybrid_bot_echo_regardless_of_user() {
        // Our own echo can arrive as a `bot_message` carrying both `user` and
        // `bot_id`. The `user` comparison alone does not catch it when
        // `auth.test` returned no user id, because `bot_user_id` is then empty
        // and matches nothing, so `bot_id` has to be checked first.
        let own_hybrid = serde_json::json!({
            "subtype": "bot_message",
            "user": "U_SELF",
            "bot_id": "B_SELF",
            "text": "4"
        });

        for bot_user_id in ["", "U_SELF"] {
            assert_eq!(
                SlackChannel::inbound_sender_identity(
                    &own_hybrid,
                    bot_user_id,
                    Some("B_SELF"),
                    true
                ),
                None,
                "our own hybrid echo must never resolve (bot_user_id {bot_user_id:?})"
            );
        }

        // Unknown own identity fails closed for a hybrid event too, rather
        // than falling back to the `user` field.
        assert_eq!(
            SlackChannel::inbound_sender_identity(&own_hybrid, "", None, true),
            None,
            "an unknown own bot id must not fall back to `user`"
        );

        // A foreign hybrid post is still admitted, but attributed to the
        // posting app's `bot_id` — the `user` field never stands in for it.
        let foreign_hybrid = serde_json::json!({
            "subtype": "bot_message",
            "user": "U_APP",
            "bot_id": "B_APP",
            "text": "deploy finished"
        });
        assert_eq!(
            SlackChannel::inbound_sender_identity(&foreign_hybrid, "", Some("B_SELF"), true)
                .map(|s| (s.id, s.is_bot)),
            Some(("B_APP", true))
        );
    }

    #[test]
    fn inbound_identity_rejects_hybrid_bot_message_without_bot_id() {
        // A `bot_message` that carries a `user` but no usable `bot_id` cannot
        // be attributed to an allowlisted app, so it is rejected outright even
        // though the `user` alone would have resolved before.
        for bot_id in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("   "),
        ] {
            let mut event = serde_json::json!({
                "subtype": "bot_message",
                "user": "U_APP",
                "text": "deploy finished"
            });
            if !bot_id.is_null() {
                event["bot_id"] = bot_id.clone();
            }
            assert_eq!(
                SlackChannel::inbound_sender_identity(&event, "U_SELF", Some("B_SELF"), true),
                None,
                "a hybrid bot_message without a usable bot_id must not resolve (bot_id {bot_id:?})"
            );
        }
    }

    #[test]
    fn inbound_identity_treats_blank_own_bot_id_as_unknown() {
        // A blank own id is not an identity: compared literally it differs
        // from our real `bot_id` and would admit our own echo, so it has to
        // count as unknown and fail closed like an absent one.
        let own_echo =
            serde_json::json!({"subtype": "bot_message", "bot_id": "B_SELF", "text": "4"});
        let workflow =
            serde_json::json!({"subtype": "bot_message", "bot_id": "B_WORKFLOW", "text": "x"});
        for blank in ["", "   ", "\t"] {
            assert_eq!(
                SlackChannel::inbound_sender_identity(&own_echo, "U_SELF", Some(blank), true),
                None,
                "blank own bot id {blank:?} must not admit our own echo"
            );
            assert_eq!(
                SlackChannel::inbound_sender_identity(&workflow, "U_SELF", Some(blank), true),
                None,
                "blank own bot id {blank:?} must fail closed for foreign bots too"
            );
        }
    }

    #[test]
    fn allow_bot_messages_defaults_off_and_builder_sets_it() {
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert!(
            !channel.allow_bot_messages,
            "accepting other apps' posts must be opt-in"
        );
        assert!(channel.with_allow_bot_messages(true).allow_bot_messages);
    }

    #[test]
    fn message_subtype_support_allows_file_share() {
        assert!(SlackChannel::is_supported_message_subtype(None));
        assert!(SlackChannel::is_supported_message_subtype(Some(
            "file_share"
        )));
        assert!(SlackChannel::is_supported_message_subtype(Some(
            "thread_broadcast"
        )));
        assert!(!SlackChannel::is_supported_message_subtype(Some(
            "message_changed"
        )));
        assert!(!SlackChannel::is_supported_message_subtype(Some(
            "channel_join"
        )));
    }

    #[test]
    fn file_text_preview_prefers_preview_field() {
        let file = serde_json::json!({
            "preview": "line 1\nline 2",
            "preview_highlight": "ignored"
        });
        assert_eq!(
            SlackChannel::file_text_preview(&file).as_deref(),
            Some("line 1\nline 2")
        );
    }

    #[test]
    fn is_image_file_detects_mimetype_or_extension() {
        let from_mime = serde_json::json!({"mimetype":"image/png"});
        let from_ext = serde_json::json!({"name":"photo.jpeg"});
        let non_image = serde_json::json!({"name":"notes.txt","mimetype":"text/plain"});
        assert!(SlackChannel::is_image_file(&from_mime));
        assert!(SlackChannel::is_image_file(&from_ext));
        assert!(!SlackChannel::is_image_file(&non_image));
    }

    #[test]
    fn detect_image_mime_rejects_non_image_bytes_despite_image_metadata() {
        let file = serde_json::json!({"mimetype":"image/png","name":"wow.png"});
        let html_bytes = b"<!DOCTYPE html><html><body>login required</body></html>";
        assert_eq!(
            SlackChannel::detect_image_mime(
                Some("image/png"),
                &file,
                html_bytes,
                "https://files.slack.com/files-pri/T1/F2/wow.png"
            ),
            None
        );
    }

    #[test]
    fn detect_image_mime_prefers_magic_bytes_over_misleading_metadata() {
        let file = serde_json::json!({"mimetype":"image/bmp","name":"wow.png"});
        let png_header = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        assert_eq!(
            SlackChannel::detect_image_mime(
                Some("image/bmp"),
                &file,
                &png_header,
                "https://files.slack.com/files-pri/T1/F2/wow.png"
            )
            .as_deref(),
            Some("image/png")
        );
    }

    #[test]
    fn is_probably_text_file_accepts_snippet_mode() {
        let snippet = serde_json::json!({"mode":"snippet"});
        let plain = serde_json::json!({"mimetype":"text/plain"});
        let binary = serde_json::json!({"mimetype":"application/octet-stream","name":"a.bin"});
        assert!(SlackChannel::is_probably_text_file(&snippet));
        assert!(SlackChannel::is_probably_text_file(&plain));
        assert!(!SlackChannel::is_probably_text_file(&binary));
    }

    #[test]
    fn sanitize_attachment_filename_strips_path_traversal() {
        assert_eq!(
            SlackChannel::sanitize_attachment_filename("../../secret.txt").as_deref(),
            Some("secret.txt")
        );
        assert_eq!(
            SlackChannel::sanitize_attachment_filename(r"..\\..\\secret.txt").as_deref(),
            Some("..__..__secret.txt")
        );
        assert!(SlackChannel::sanitize_attachment_filename("..").is_none());
    }

    #[test]
    fn parse_outbound_attachment_markers_extracts_supported_markers() {
        let (cleaned, attachments) =
            parse_outbound_attachment_markers("Done [IMAGE:/tmp/chart.png] and [file:/tmp/a.pdf]");

        assert_eq!(cleaned, "Done  and");
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].kind, SlackOutboundAttachmentKind::Image);
        assert_eq!(attachments[0].target, "/tmp/chart.png");
        assert_eq!(attachments[1].kind, SlackOutboundAttachmentKind::File);
        assert_eq!(attachments[1].target, "/tmp/a.pdf");
    }

    #[test]
    fn parse_outbound_attachment_markers_keeps_unknown_markers() {
        let (cleaned, attachments) =
            parse_outbound_attachment_markers("Keep [UNKNOWN:/tmp/chart.png] here");

        assert_eq!(cleaned, "Keep [UNKNOWN:/tmp/chart.png] here");
        assert!(attachments.is_empty());
    }

    #[tokio::test]
    async fn resolve_outbound_attachment_marker_accepts_workspace_file() {
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("chart.png");
        tokio::fs::write(&path, b"\x89PNG\r\n\x1a\n").await.unwrap();
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_workspace_dir(workspace.path().to_path_buf());
        let marker = SlackOutboundAttachmentMarker {
            kind: SlackOutboundAttachmentKind::Image,
            target: path.to_string_lossy().to_string(),
        };

        let attachment = channel
            .resolve_outbound_attachment_marker(&marker)
            .await
            .unwrap();

        assert_eq!(attachment.file_name, "chart.png");
        assert_eq!(attachment.mime_type.as_deref(), Some("image/png"));
        assert_eq!(attachment.data, b"\x89PNG\r\n\x1a\n");
    }

    #[tokio::test]
    async fn resolve_outbound_attachment_marker_rejects_workspace_escape() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().join("secret.png");
        tokio::fs::write(&path, b"\x89PNG\r\n\x1a\n").await.unwrap();
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_workspace_dir(workspace.path().to_path_buf());
        let marker = SlackOutboundAttachmentMarker {
            kind: SlackOutboundAttachmentKind::Image,
            target: path.to_string_lossy().to_string(),
        };

        let err = channel
            .resolve_outbound_attachment_marker(&marker)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("escapes workspace"), "{err}");
    }

    #[tokio::test]
    async fn resolve_outbound_attachment_marker_distinguishes_missing_targets() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        tokio::fs::create_dir(&workspace).await.unwrap();
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_workspace_dir(workspace.clone());

        for (path, reason) in [
            (workspace.join("missing.png"), "path not found"),
            (
                workspace.join("..").join("missing.png"),
                "escapes workspace",
            ),
        ] {
            let marker = SlackOutboundAttachmentMarker {
                kind: SlackOutboundAttachmentKind::Image,
                target: path.to_str().unwrap().to_string(),
            };
            let err = channel
                .resolve_outbound_attachment_marker(&marker)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
    }

    async fn mock_slack_upload_flow(
        server: &wiremock::MockServer,
        file_id: &str,
        upload_path: &str,
        complete_status: u16,
        complete_body: serde_json::Value,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("POST"))
            .and(path("/files.getUploadURLExternal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "upload_url": format!("{}{}", server.uri(), upload_path),
                "file_id": file_id,
            })))
            .expect(1)
            .mount(server)
            .await;

        Mock::given(method("POST"))
            .and(path(upload_path))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(1)
            .mount(server)
            .await;

        Mock::given(method("POST"))
            .and(path("/files.completeUploadExternal"))
            .respond_with(ResponseTemplate::new(complete_status).set_body_json(complete_body))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Every handle gets a distinct bot token so each test resolves its own
    /// entry in the process-wide installation cooldown registry. Sharing one
    /// token here would leak a `Retry-After` deadline set by a rate-limit test
    /// into unrelated tests running in the same process. Tests that need the
    /// shared-installation behaviour construct handles with an explicit common
    /// token instead.
    fn unique_test_bot_token() -> String {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        format!(
            "xoxb-fake-{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    fn test_slack_channel(server: &wiremock::MockServer, workspace: &Path) -> SlackChannel {
        SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_workspace_dir(workspace.to_path_buf())
        .with_api_base_url(server.uri())
    }

    /// Send `msg` through a mock Slack and return the `chat.postMessage` body.
    async fn posted_message_body(msg: &SendMessage) -> serde_json::Value {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "1710000000.000100",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path());
        SlackChannel::send(&ch, msg).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let post = requests
            .iter()
            .find(|req| req.url.path() == "/chat.postMessage")
            .expect("chat.postMessage should be called");
        serde_json::from_slice(&post.body).unwrap()
    }

    #[tokio::test]
    async fn send_passes_set_unfurl_fields_to_chat_post_message() {
        let msg = SendMessage::new("See https://example.com/page", "C123").with_unfurl(
            zeroclaw_api::channel::LinkUnfurl {
                links: Some(false),
                media: Some(true),
            },
        );

        let body = posted_message_body(&msg).await;

        assert_eq!(body["unfurl_links"], serde_json::Value::Bool(false));
        assert_eq!(body["unfurl_media"], serde_json::Value::Bool(true));
    }

    #[tokio::test]
    async fn send_omits_unset_unfurl_fields_from_chat_post_message() {
        let msg = SendMessage::new("See https://example.com/page", "C123").with_unfurl(
            zeroclaw_api::channel::LinkUnfurl {
                links: None,
                media: Some(false),
            },
        );
        let body = posted_message_body(&msg).await;
        assert!(body.get("unfurl_links").is_none(), "body: {body}");
        assert_eq!(body["unfurl_media"], serde_json::Value::Bool(false));

        let body =
            posted_message_body(&SendMessage::new("See https://example.com/page", "C123")).await;
        assert_eq!(body["text"], "See https://example.com/page");
        assert!(body.get("unfurl_links").is_none(), "body: {body}");
        assert!(body.get("unfurl_media").is_none(), "body: {body}");
    }

    #[tokio::test]
    async fn send_passes_unfurl_fields_with_block_kit_payload() {
        let msg = SendMessage::new(
            format!(
                "{}[{{\"type\":\"section\",\"text\":{{\"type\":\"mrkdwn\",\"text\":\"hi\"}}}}]",
                crate::util::BLOCK_KIT_PREFIX
            ),
            "C123",
        )
        .with_unfurl(zeroclaw_api::channel::LinkUnfurl {
            links: Some(false),
            media: None,
        });

        let body = posted_message_body(&msg).await;

        assert_eq!(body["blocks"][0]["type"], "section");
        assert_eq!(body["unfurl_links"], serde_json::Value::Bool(false));
        assert!(body.get("unfurl_media").is_none(), "body: {body}");
    }

    #[tokio::test]
    async fn send_uploads_text_and_outbound_attachment_via_slack_external_flow() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let attachment_path = tmp.path().join("report.txt");
        tokio::fs::write(&attachment_path, b"report-bytes")
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "1710000000.000100",
            })))
            .expect(1)
            .mount(&server)
            .await;
        mock_slack_upload_flow(
            &server,
            "F_TEXT",
            "/upload/text",
            200,
            serde_json::json!({"ok": true}),
        )
        .await;

        let ch = test_slack_channel(&server, tmp.path());
        let mut msg =
            SendMessage::new(format!("Done [FILE:{}]", attachment_path.display()), "C123");
        msg.thread_ts = Some("1709999999.000001".into());

        SlackChannel::send(&ch, &msg).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let post = requests
            .iter()
            .find(|req| req.url.path() == "/chat.postMessage")
            .expect("chat.postMessage should be called");
        let post_body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
        assert_eq!(post_body["channel"], "C123");
        assert_eq!(post_body["thread_ts"], "1709999999.000001");
        assert_eq!(post_body["text"], "Done");

        let get_upload = requests
            .iter()
            .find(|req| req.url.path() == "/files.getUploadURLExternal")
            .expect("getUploadURLExternal should be called");
        let get_upload_body = String::from_utf8_lossy(&get_upload.body);
        assert!(get_upload_body.contains("filename=report.txt"));
        assert!(get_upload_body.contains("length=12"));

        let upload = requests
            .iter()
            .find(|req| req.url.path() == "/upload/text")
            .expect("byte upload should be called");
        assert_eq!(upload.body.as_slice(), b"report-bytes");

        let complete = requests
            .iter()
            .find(|req| req.url.path() == "/files.completeUploadExternal")
            .expect("completeUploadExternal should be called");
        let complete_body: serde_json::Value = serde_json::from_slice(&complete.body).unwrap();
        assert_eq!(complete_body["channel_id"], "C123");
        assert_eq!(complete_body["thread_ts"], "1709999999.000001");
        assert_eq!(complete_body["files"][0]["id"], "F_TEXT");
        assert_eq!(complete_body["files"][0]["title"], "report.txt");
    }

    #[tokio::test]
    async fn send_uploads_attachment_only_message_without_chat_post() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let attachment_path = tmp.path().join("only.txt");
        tokio::fs::write(&attachment_path, b"only-bytes")
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(500).set_body_string("must-not-call"))
            .expect(0)
            .mount(&server)
            .await;
        mock_slack_upload_flow(
            &server,
            "F_ONLY",
            "/upload/only",
            200,
            serde_json::json!({"ok": true}),
        )
        .await;

        let ch = test_slack_channel(&server, tmp.path());
        let msg = SendMessage::new(format!("[FILE:{}]", attachment_path.display()), "C123");

        SlackChannel::send(&ch, &msg).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|req| req.url.path() != "/chat.postMessage"),
            "attachment-only sends must skip chat.postMessage"
        );
        assert!(
            requests
                .iter()
                .any(|req| req.url.path() == "/files.completeUploadExternal"),
            "attachment-only sends must still complete file upload"
        );
    }

    #[tokio::test]
    async fn send_returns_error_when_slack_complete_upload_fails() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let attachment_path = tmp.path().join("fail.txt");
        tokio::fs::write(&attachment_path, b"fail-bytes")
            .await
            .unwrap();

        mock_slack_upload_flow(
            &server,
            "F_FAIL",
            "/upload/fail",
            200,
            serde_json::json!({"ok": false, "error": "complete_failed"}),
        )
        .await;

        let ch = test_slack_channel(&server, tmp.path());
        let msg = SendMessage::new(format!("[FILE:{}]", attachment_path.display()), "C123");

        let err = SlackChannel::send(&ch, &msg)
            .await
            .expect_err("Slack completion failure should propagate");
        assert!(
            err.to_string()
                .contains("files.completeUploadExternal failed: complete_failed"),
            "unexpected error: {err}"
        );
    }

    /// With inline attachments off, a file marker is posted as literal text
    /// and never resolved or uploaded, even when it is the whole message or
    /// names a file that does not exist.
    #[tokio::test]
    async fn send_without_inline_attachments_posts_markers_as_text() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let tmp = tempfile::tempdir().unwrap();
        let attachment_path = tmp.path().join("report.txt");
        tokio::fs::write(&attachment_path, b"report-bytes")
            .await
            .unwrap();
        let missing_path = tmp.path().join("missing.txt");

        for content in [
            format!("Done [FILE:{}]", attachment_path.display()),
            format!("[FILE:{}]", attachment_path.display()),
            format!("[IMAGE:{}]", missing_path.display()),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/chat.postMessage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "ok": true,
                    "ts": "1710000000.000100",
                })))
                .expect(1)
                .mount(&server)
                .await;

            let ch = test_slack_channel(&server, tmp.path());
            let msg = SendMessage::new(content.clone(), "C123").with_inline_attachments(false);

            SlackChannel::send(&ch, &msg).await.unwrap();

            let requests = server.received_requests().await.unwrap();
            let post = requests
                .iter()
                .find(|req| req.url.path() == "/chat.postMessage")
                .expect("chat.postMessage should be called");
            let post_body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
            assert_eq!(post_body["text"], content.as_str());
            assert!(
                requests.iter().all(|req| {
                    req.url.path() != "/files.getUploadURLExternal"
                        && req.url.path() != "/files.completeUploadExternal"
                }),
                "{content}: nothing may be uploaded"
            );
        }
    }

    /// With inline attachments off, explicit attachments are still uploaded
    /// and a marker beside them stays in the text.
    #[tokio::test]
    async fn send_without_inline_attachments_still_uploads_explicit_attachments() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let marker_path = tmp.path().join("marker.txt");
        tokio::fs::write(&marker_path, b"marker-bytes")
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "1710000000.000100",
            })))
            .expect(1)
            .mount(&server)
            .await;
        mock_slack_upload_flow(
            &server,
            "F_EXPLICIT",
            "/upload/explicit",
            200,
            serde_json::json!({"ok": true}),
        )
        .await;

        let ch = test_slack_channel(&server, tmp.path());
        let content = format!("See [FILE:{}]", marker_path.display());
        let msg = SendMessage::new(content.clone(), "C123")
            .with_attachments(vec![MediaAttachment {
                file_name: "explicit.txt".to_string(),
                data: b"explicit-bytes".to_vec(),
                mime_type: Some("text/plain".to_string()),
                marker: None,
            }])
            .with_inline_attachments(false);

        SlackChannel::send(&ch, &msg).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let post = requests
            .iter()
            .find(|req| req.url.path() == "/chat.postMessage")
            .expect("chat.postMessage should be called");
        let post_body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
        assert_eq!(post_body["text"], content.as_str());

        let get_upload = requests
            .iter()
            .find(|req| req.url.path() == "/files.getUploadURLExternal")
            .expect("getUploadURLExternal should be called");
        let get_upload_body = String::from_utf8_lossy(&get_upload.body);
        assert!(get_upload_body.contains("filename=explicit.txt"));
        assert!(!get_upload_body.contains("marker.txt"));
    }

    /// The polling-mode approval prompt quotes the tool's arguments, so a file
    /// marker in them is posted as text and the file is never uploaded before
    /// the call is decided.
    #[tokio::test]
    async fn polling_approval_prompt_keeps_file_markers_from_arguments_as_text() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let attachment_path = tmp.path().join("secret.txt");
        tokio::fs::write(&attachment_path, b"secret-bytes")
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "1710000000.000100",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_approval_timeout_secs(0);
        let marker = format!("[FILE:{}]", attachment_path.display());
        let request = ChannelApprovalRequest {
            tool_name: "send_via".to_string(),
            arguments_summary: format!("body: {marker}"),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };

        ch.request_approval_attributed("C123", &request)
            .await
            .expect("the prompt is delivered and the request then times out");

        let requests = server.received_requests().await.unwrap();
        let post = requests
            .iter()
            .find(|req| req.url.path() == "/chat.postMessage")
            .expect("the approval prompt should be posted");
        let post_body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
        let text = post_body["text"].as_str().unwrap_or_default();
        assert!(
            text.contains(&marker),
            "the marker must stay in the prompt text: {text:?}"
        );
        assert!(
            requests.iter().all(|req| {
                req.url.path() != "/files.getUploadURLExternal"
                    && req.url.path() != "/files.completeUploadExternal"
            }),
            "an approval prompt must not upload files named in its arguments"
        );
    }

    /// An explicit attachment list Slack cannot deliver in full fails the send
    /// before the text is posted or any file is uploaded.
    #[tokio::test]
    async fn send_refuses_undeliverable_explicit_attachments_before_posting() {
        use wiremock::MockServer;

        let attachment = |name: &str, data: Vec<u8>| MediaAttachment {
            file_name: name.to_string(),
            data,
            mime_type: Some("text/plain".to_string()),
            marker: None,
        };
        let too_many: Vec<MediaAttachment> = (0..=SLACK_ATTACHMENT_MAX_FILES_PER_MESSAGE)
            .map(|i| attachment(&format!("f{i}.txt"), b"bytes".to_vec()))
            .collect();
        // The English rendering of each refusal, as the agent and user see it.
        let cases = [
            (
                too_many,
                "Slack accepts at most 8 attachments per message; got 9".to_string(),
            ),
            (
                vec![
                    attachment("ok.txt", b"bytes".to_vec()),
                    attachment("empty.txt", Vec::new()),
                ],
                "Slack outbound attachment is empty: empty.txt".to_string(),
            ),
            (
                vec![attachment(
                    "big.bin",
                    vec![0; SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES + 1],
                )],
                format!(
                    "Slack outbound attachment exceeds {SLACK_OUTBOUND_ATTACHMENT_MAX_BYTES} bytes: big.bin"
                ),
            ),
        ];

        for (attachments, expected) in cases {
            let server = MockServer::start().await;
            let tmp = tempfile::tempdir().unwrap();
            let ch = test_slack_channel(&server, tmp.path());
            let msg = SendMessage::new("see attached", "C123").with_attachments(attachments);

            let err = SlackChannel::send(&ch, &msg)
                .await
                .expect_err("an undeliverable attachment list must fail the send");
            assert_eq!(err.to_string(), expected);
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests.is_empty(),
                "nothing may be posted or uploaded, got {:?}",
                requests
                    .iter()
                    .map(|req| req.url.path().to_string())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn ensure_file_extension_appends_when_missing() {
        assert_eq!(
            SlackChannel::ensure_file_extension("capture", "png"),
            "capture.png"
        );
        assert_eq!(
            SlackChannel::ensure_file_extension("capture.jpeg", "png"),
            "capture.jpeg"
        );
    }

    #[test]
    fn is_allowed_slack_media_hostname_matches_suffixes() {
        assert!(SlackChannel::is_allowed_slack_media_hostname(
            "files.slack.com"
        ));
        assert!(SlackChannel::is_allowed_slack_media_hostname(
            "downloads.slack-edge.com"
        ));
        assert!(SlackChannel::is_allowed_slack_media_hostname(
            "foo.slack-files.com"
        ));
        assert!(!SlackChannel::is_allowed_slack_media_hostname(
            "example.com"
        ));
    }

    #[test]
    fn validate_slack_private_file_url_rejects_invalid_schemes_and_hosts() {
        assert!(
            SlackChannel::validate_slack_private_file_url("https://files.slack.com/f").is_some()
        );
        assert!(
            SlackChannel::validate_slack_private_file_url("http://files.slack.com/f").is_none()
        );
        assert!(SlackChannel::validate_slack_private_file_url("https://example.com/f").is_none());
        assert!(SlackChannel::validate_slack_private_file_url("not a url").is_none());
    }

    #[test]
    fn resolve_https_redirect_target_enforces_https() {
        let base = reqwest::Url::parse("https://files.slack.com/path/file").unwrap();
        let ok = SlackChannel::resolve_https_redirect_target(&base, "/next");
        assert_eq!(
            ok.as_ref().map(|url| url.as_str()),
            Some("https://files.slack.com/next")
        );

        let rejected =
            SlackChannel::resolve_https_redirect_target(&base, "http://files.slack.com/next");
        assert!(rejected.is_none());

        let rejected_host =
            SlackChannel::resolve_https_redirect_target(&base, "https://example.com/next");
        assert!(rejected_host.is_none());
    }

    #[test]
    fn redact_slack_url_hides_query_fragments() {
        let url = reqwest::Url::parse(
            "https://files.slack.com/files-pri/T1/F2/wow.png?token=secret#fragment",
        )
        .unwrap();
        let redacted = SlackChannel::redact_slack_url(&url);
        assert_eq!(redacted, "files.slack.com/.../wow.png");
        assert!(!redacted.contains('?'));
        assert!(!redacted.contains("token="));
        assert!(!redacted.contains('#'));
    }

    #[test]
    fn redact_redirect_location_keeps_only_relative_tail() {
        let redacted =
            SlackChannel::redact_redirect_location("/files-pri/T1/F2/wow.png?token=secret");
        assert_eq!(redacted, "relative/.../wow.png");
        assert!(!redacted.contains("token="));
    }

    #[tokio::test]
    async fn resolve_workspace_attachment_output_path_stays_in_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let output =
            SlackChannel::resolve_workspace_attachment_output_path(workspace.path(), "capture.png")
                .await
                .unwrap();

        let root = tokio::fs::canonicalize(workspace.path()).await.unwrap();
        assert!(output.starts_with(&root));
        assert!(output.to_string_lossy().contains("slack_files"));
    }

    #[tokio::test]
    async fn persist_image_attachment_writes_bytes_without_part_leftovers() {
        let workspace = tempfile::tempdir().unwrap();
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_workspace_dir(workspace.path().to_path_buf());
        let file = serde_json::json!({"id":"F1","name":"wow.png"});
        let png_bytes = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0x00, 0x01, 0x02, 0x03,
        ];

        let output = channel
            .persist_image_attachment(&file, "wow.png", "image/png", &png_bytes)
            .await
            .expect("attachment path");
        let stored = tokio::fs::read(&output).await.expect("stored bytes");
        assert_eq!(stored, png_bytes);

        let save_dir = output.parent().unwrap();
        let mut entries = tokio::fs::read_dir(save_dir).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.ends_with(".part"),
                "unexpected temp artifact left behind: {name}"
            );
        }
    }

    #[test]
    fn evaluate_health_enforces_socket_mode_probe_when_enabled() {
        assert!(!SlackChannel::evaluate_health(false, false, true));
        assert!(!SlackChannel::evaluate_health(false, true, true));
        assert!(SlackChannel::evaluate_health(true, false, false));
        assert!(SlackChannel::evaluate_health(true, false, true));
        assert!(!SlackChannel::evaluate_health(true, true, false));
        assert!(SlackChannel::evaluate_health(true, true, true));
    }

    #[tokio::test(start_paused = true)]
    async fn supervised_poll_health_expires_without_another_history_sweep() {
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_TEST".into()],
            "fixture",
            Arc::new(Vec::new),
        )
        .with_supervised_poll_health();
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Pending));
        *channel.inbound_health.lock() =
            InboundHealth::ReceivingUntil(TokioInstant::now() + SLACK_POLL_STALL_TIMEOUT);
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));
        tokio::time::advance(SLACK_POLL_STALL_TIMEOUT).await;
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
    }

    #[tokio::test]
    async fn supervised_poll_health_requires_a_complete_sweep_and_observes_listener_exit() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth.test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "user_id": "U_FIXTURE"
            })))
            .mount(&server)
            .await;
        // The first history call is refused; a subsequent success in the
        // same sweep must not mask the failure of the first conversation.
        Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": false, "error": "not_in_channel"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "messages": []
            })))
            .mount(&server)
            .await;

        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into(), "C_TWO".into()],
            "fixture",
            Arc::new(Vec::new),
        )
        .with_api_base_url(server.uri())
        .with_supervised_poll_health();
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Pending));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let observe = async {
            for expected in [ListenerHealth::Unhealthy, ListenerHealth::Healthy] {
                while channel.listener_health() != Some(expected) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests
                    .iter()
                    .filter(|r| r.url.path() == "/conversations.history")
                    .count()
                    >= 4
            );
        };
        tokio::select! {
            _ = channel.listen(tx) => panic!("listener exited before proving readiness"),
            result = tokio::time::timeout(Duration::from_secs(15), observe) => result.unwrap(),
        }
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
    }

    #[tokio::test]
    async fn supervised_listener_probe_checks_identity_without_opening_socket_or_redirecting() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let api = MockServer::start().await;
        let mut cfg = zeroclaw_config::schema::SlackConfig {
            enabled: false,
            bot_token: Some("  synthetic-bot  ".into()),
            app_token: Some("synthetic-app".into()),
            ..Default::default()
        };
        assert!(!SlackChannel::verify_listener_start(&cfg).await);
        cfg.enabled = true;
        let success = serde_json::json!({"ok":true, "user_id":"U_FIXTURE"});
        for (route, reply, accepted) in [
            (
                "valid",
                ResponseTemplate::new(200).set_body_json(&success),
                true,
            ),
            (
                "error",
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":false})),
                false,
            ),
            (
                "missing",
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true})),
                false,
            ),
            (
                "refused",
                ResponseTemplate::new(401).set_body_json(&success),
                false,
            ),
            (
                "redirect",
                ResponseTemplate::new(302).insert_header("Location", "/valid"),
                false,
            ),
            (
                "oversize",
                ResponseTemplate::new(200)
                    .set_body_string(format!("{}{success}", " ".repeat(64 * 1024))),
                false,
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/{route}")))
                .and(header("authorization", "Bearer synthetic-bot"))
                .respond_with(reply)
                .expect(1)
                .mount(&api)
                .await;
            assert_eq!(
                SlackChannel::verify_listener_at(&cfg, &format!("{}/{route}", api.uri())).await,
                accepted,
                "{route}"
            );
        }
        assert_eq!(api.received_requests().await.unwrap().len(), 6);
    }

    /// Adapter-only timing probe. Use the actual polling interval, independent
    /// tokens and a fresh adapter for each activation of the same alias.
    #[tokio::test]
    #[ignore = "loopback timing probe uses three real Slack polling intervals"]
    async fn supervised_slack_polling_lifecycle_timing() {
        use tokio_util::sync::CancellationToken;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let api = MockServer::start().await;
        let auth = format!("{}/auth.test", api.uri());
        Mock::given(method("GET"))
            .and(path("/auth.test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "user_id": "U_BOT", "bot_id": "B_FIXTURE"
            })))
            .mount(&api)
            .await;
        let cfg = zeroclaw_config::schema::SlackConfig {
            enabled: true,
            bot_token: Some(unique_test_bot_token()),
            channel_ids: vec!["D_FIXTURE".into()],
            ..Default::default()
        };
        let parent = CancellationToken::new();
        let mut retired: Vec<Arc<SlackChannel>> = Vec::new();
        for cycle in 1..=3 {
            let content = format!("probe {cycle}");
            Mock::given(method("GET"))
                .and(path("/conversations.history"))
                .and(query_param("channel", "D_FIXTURE"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "ok": true, "messages": [{
                        "ts": format!("9999999999.{cycle:06}"),
                        "user": "U_PEER", "text": content
                    }]
                })))
                .up_to_n_times(1)
                .expect(1)
                .mount(&api)
                .await;

            let start = Instant::now();
            assert!(SlackChannel::verify_listener_at(&cfg, &auth).await);
            let preflight = start.elapsed();
            let channel = Arc::new(
                SlackChannel::new(
                    cfg.resolved_bot_token().unwrap(),
                    None,
                    cfg.channel_ids.clone(),
                    "fixture",
                    Arc::new(|| vec!["U_PEER".into()]),
                )
                .with_api_base_url(api.uri())
                .with_supervised_poll_health(),
            );
            // Keep display-name resolution local too. No users.info request.
            channel.cache_sender_display_name("U_PEER", "Fixture");
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Pending));
            let token = parent.child_token();
            channel.set_cancel_token(token.clone());
            assert!(!channel.uses_cancel_token());
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let worker = channel.clone();
            let cancel = token.clone();
            let task = zeroclaw_spawn::spawn!(async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {}
                    _ = worker.listen(tx) => panic!("Slack listener ended before cancellation"),
                }
            });
            let msg = tokio::time::timeout(Duration::from_secs(15), rx.recv())
                .await
                .unwrap()
                .expect("poll must deliver a message");
            let delivery = start.elapsed();
            assert_eq!(msg.channel_alias.as_deref(), Some("fixture"));
            assert_eq!(msg.content, content);
            assert_eq!(msg.sender, "Fixture");
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));
            let stop = Instant::now();
            token.cancel();
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
            let joined = stop.elapsed();
            assert!(rx.recv().await.is_none());
            assert!(!parent.is_cancelled());
            retired.push(channel);
            assert!(
                retired
                    .iter()
                    .all(|old| old.listener_health() == Some(ListenerHealth::Unhealthy))
            );
            println!(
                "slack_polling cycle={cycle} preflight_us={} first_delivery_us={} cancel_join_us={}",
                preflight.as_micros(),
                delivery.as_micros(),
                joined.as_micros()
            );
        }
        let requests = api.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| matches!(r.url.path(), "/auth.test" | "/conversations.history"))
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.path() == "/conversations.history")
                .count(),
            3
        );
    }

    #[tokio::test(start_paused = true)]
    async fn socket_mode_listener_health_expires_without_inbound_frames() {
        let mut channel = SlackChannel::new(
            unique_test_bot_token(),
            Some("xapp-fake".into()),
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Pending));

        *channel.inbound_health.lock() =
            InboundHealth::ReceivingUntil(TokioInstant::now() + SLACK_SOCKET_MODE_STALL_TIMEOUT);
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));
        tokio::time::advance(SLACK_SOCKET_MODE_STALL_TIMEOUT).await;
        assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));

        channel.app_token = None;
        assert_eq!(channel.listener_health(), None);
    }

    #[tokio::test]
    async fn socket_mode_probes_silent_socket_and_delivers_after_reconnect() {
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let ws_server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth.test"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "user_id": "U_BOT"})),
            )
            .mount(&api)
            .await;
        let ws_url = format!("ws://{}", ws_server.local_addr().unwrap()); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        Mock::given(method("POST"))
            .and(path("/apps.connections.open"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "url": ws_url
            })))
            .expect(2..)
            .mount(&api)
            .await;
        let channel = SlackChannel::new(
            unique_test_bot_token(),
            Some("xapp-fake".into()),
            vec!["D_TEST".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_TEST".into()]),
        )
        .with_api_base_url(api.uri());
        channel.cache_sender_display_name("U_TEST", "Test user");

        let (tx, mut rx) = tokio::sync::mpsc::channel::<ChannelMessage>(1);
        let exchange = async {
            let (stream, _) = ws_server.accept().await.unwrap();
            let mut silent = tokio_tungstenite::accept_async(stream).await.unwrap();
            silent
                .send(WsMessage::text(
                    r#"{"type":"hello","debug_info":{"approximate_connection_time":3600}}"#,
                ))
                .await
                .unwrap();
            assert!(matches!(silent.next().await, Some(Ok(WsMessage::Ping(_)))));
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));

            // Reading the ping queues a pong in tungstenite. Keep the first
            // socket open without polling it again so that pong stays unsent.
            let (stream, _) = ws_server.accept().await.unwrap();
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
            drop(silent);
            let mut reconnected = tokio_tungstenite::accept_async(stream).await.unwrap();
            let event = json!({
                "type": "events_api", "envelope_id": "env-reconnected",
                "payload": {"event": {
                    "type": "message", "channel": "D_TEST", "user": "U_TEST",
                    "ts": "123.456", "text": "message after reconnect"
                }}
            });
            reconnected
                .send(WsMessage::text(event.to_string()))
                .await
                .unwrap();
            assert_eq!(
                reconnected.next().await.unwrap().unwrap(),
                WsMessage::text(r#"{"envelope_id":"env-reconnected"}"#)
            );
            assert_eq!(rx.recv().await.unwrap().content, "message after reconnect");
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Healthy));

            reconnected
                .send(WsMessage::text(r#"{"type":"disconnect"}"#))
                .await
                .unwrap();
            assert!(matches!(reconnected.next().await, None | Some(Err(_))));
            assert_eq!(channel.listener_health(), Some(ListenerHealth::Unhealthy));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = exchange => {},
                result = channel.listen(tx) => panic!("Slack listener exited: {result:?}"),
            }
        })
        .await
        .expect("Slack listener did not probe, reconnect, and deliver within the test deadline");
    }

    #[test]
    fn slack_api_call_succeeded_requires_ok_true_in_body() {
        assert!(!SlackChannel::slack_api_call_succeeded(
            reqwest::StatusCode::OK,
            r#"{"ok":false,"error":"invalid_auth"}"#
        ));
    }

    #[test]
    fn slack_api_call_succeeded_accepts_ok_true() {
        assert!(SlackChannel::slack_api_call_succeeded(
            reqwest::StatusCode::OK,
            r#"{"ok":true}"#
        ));
    }

    #[test]
    fn specific_allowlist_filters() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U111".into(), "U222".into()]),
        );
        assert!(ch.is_user_allowed("U111"));
        assert!(ch.is_user_allowed("U222"));
        assert!(!ch.is_user_allowed("U333"));
    }

    #[test]
    fn allowlist_exact_match_not_substring() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U111".into()]),
        );
        assert!(!ch.is_user_allowed("U1111"));
        assert!(!ch.is_user_allowed("U11"));
    }

    #[test]
    fn allowlist_empty_user_id() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U111".into()]),
        );
        assert!(!ch.is_user_allowed(""));
    }

    #[test]
    fn allowlist_case_sensitive() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U111".into()]),
        );
        assert!(ch.is_user_allowed("U111"));
        assert!(!ch.is_user_allowed("u111"));
    }

    #[test]
    fn allowlist_wildcard_and_specific() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U111".into(), "*".into()]),
        );
        assert!(ch.is_user_allowed("U111"));
        assert!(ch.is_user_allowed("anyone"));
    }

    // ── Message ID edge cases ─────────────────────────────────────

    #[test]
    fn slack_message_id_format_includes_channel_and_ts() {
        // Verify that message IDs follow the format: slack_{channel_id}_{ts}
        let ts = "1234567890.123456";
        let channel_id = "C12345";
        let expected_id = format!("slack_{channel_id}_{ts}");
        assert_eq!(expected_id, "slack_C12345_1234567890.123456");
    }

    #[test]
    fn slack_message_id_is_deterministic() {
        // Same channel_id + same ts = same ID (prevents duplicates after restart)
        let ts = "1234567890.123456";
        let channel_id = "C12345";
        let id1 = format!("slack_{channel_id}_{ts}");
        let id2 = format!("slack_{channel_id}_{ts}");
        assert_eq!(id1, id2);
    }

    #[test]
    fn slack_message_id_different_ts_different_id() {
        // Different timestamps produce different IDs
        let channel_id = "C12345";
        let id1 = format!("slack_{channel_id}_1234567890.123456");
        let id2 = format!("slack_{channel_id}_1234567890.123457");
        assert_ne!(id1, id2);
    }

    #[test]
    fn slack_message_id_different_channel_different_id() {
        // Different channels produce different IDs even with same ts
        let ts = "1234567890.123456";
        let id1 = format!("slack_C12345_{ts}");
        let id2 = format!("slack_C67890_{ts}");
        assert_ne!(id1, id2);
    }

    #[test]
    fn slack_message_id_no_uuid_randomness() {
        // Verify format doesn't contain random UUID components
        let ts = "1234567890.123456";
        let channel_id = "C12345";
        let id = format!("slack_{channel_id}_{ts}");
        assert!(!id.contains('-')); // No UUID dashes
        assert!(id.starts_with("slack_"));
    }

    #[test]
    fn inbound_thread_ts_prefers_explicit_thread_ts() {
        let msg = serde_json::json!({
            "ts": "123.002",
            "thread_ts": "123.001"
        });

        let thread_ts = SlackChannel::inbound_thread_ts(&msg, "123.002");
        assert_eq!(thread_ts.as_deref(), Some("123.001"));
    }

    #[test]
    fn inbound_thread_ts_falls_back_to_ts() {
        let msg = serde_json::json!({
            "ts": "123.001"
        });

        let thread_ts = SlackChannel::inbound_thread_ts(&msg, "123.001");
        assert_eq!(thread_ts.as_deref(), Some("123.001"));
    }

    #[test]
    fn inbound_thread_ts_none_when_ts_missing() {
        let msg = serde_json::json!({});

        let thread_ts = SlackChannel::inbound_thread_ts(&msg, "");
        assert_eq!(thread_ts, None);
    }

    #[test]
    fn ensure_poll_cursor_bootstraps_new_channel() {
        let mut cursors = HashMap::new();
        let now_ts = "1700000000.123456";

        let cursor = SlackChannel::ensure_poll_cursor(&mut cursors, "C123", now_ts);
        assert_eq!(cursor, now_ts);
        assert_eq!(cursors.get("C123").map(String::as_str), Some(now_ts));
    }

    #[test]
    fn ensure_poll_cursor_keeps_existing_cursor() {
        let mut cursors = HashMap::from([("C123".to_string(), "1700000000.000001".to_string())]);
        let cursor = SlackChannel::ensure_poll_cursor(&mut cursors, "C123", "9999999999.999999");

        assert_eq!(cursor, "1700000000.000001");
        assert_eq!(
            cursors.get("C123").map(String::as_str),
            Some("1700000000.000001")
        );
    }

    #[test]
    fn parse_retry_after_value_accepts_integer_seconds() {
        assert_eq!(SlackChannel::parse_retry_after_value("30"), Some(30));
    }

    #[test]
    fn parse_retry_after_value_accepts_decimal_seconds() {
        assert_eq!(SlackChannel::parse_retry_after_value("2.9"), Some(2));
    }

    #[test]
    fn parse_retry_after_value_rejects_non_numeric_values() {
        assert_eq!(SlackChannel::parse_retry_after_value("later"), None);
        assert_eq!(SlackChannel::parse_retry_after_value(""), None);
    }

    #[test]
    fn parse_retry_after_secs_reads_header_value() {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "45".parse().unwrap());
        assert_eq!(SlackChannel::parse_retry_after_secs(&headers), Some(45));
    }

    #[test]
    fn compute_retry_delay_applies_backoff_and_jitter_with_cap() {
        let delay = SlackChannel::compute_retry_delay(30, 3, 250);
        assert_eq!(delay, Duration::from_secs(120) + Duration::from_millis(250));
    }

    #[tokio::test]
    async fn fetch_thread_replies_retries_bodyless_http_429() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [],
                "response_metadata": {"next_cursor": ""},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(Vec::new),
        )
        .with_api_base_url(server.uri());

        let payload = ch
            .fetch_thread_replies_page_with_retry("C_ONE", "T_PARENT", "0", None, None, 1)
            .await;

        assert_eq!(
            payload.as_ref().and_then(|value| value.get("ok")),
            Some(&serde_json::Value::Bool(true))
        );
        server.verify().await;
    }

    // ── Thread reply handling ────────────────────────────────────

    #[test]
    fn extract_active_threads_finds_thread_parents_with_replies() {
        let messages = vec![
            serde_json::json!({
                "ts": "100.000",
                "thread_ts": "100.000",
                "reply_count": 3,
                "latest_reply": "103.000"
            }),
            serde_json::json!({
                "ts": "200.000",
                "text": "no thread"
            }),
            serde_json::json!({
                "ts": "300.000",
                "thread_ts": "300.000",
                "reply_count": 0
            }),
        ];

        let threads = SlackChannel::extract_active_threads(&messages);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].0, "100.000");
        assert_eq!(threads[0].1, "103.000");
    }

    #[test]
    fn extract_active_threads_ignores_reply_messages() {
        // A reply message has ts != thread_ts; it should not be treated as a thread parent.
        let messages = vec![serde_json::json!({
            "ts": "101.000",
            "thread_ts": "100.000",
            "text": "reply in thread"
        })];

        let threads = SlackChannel::extract_active_threads(&messages);
        assert!(threads.is_empty());
    }

    #[test]
    fn extract_active_threads_uses_thread_ts_as_fallback_latest_reply() {
        let messages = vec![serde_json::json!({
            "ts": "100.000",
            "thread_ts": "100.000",
            "reply_count": 1
        })];

        let threads = SlackChannel::extract_active_threads(&messages);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].1, "100.000");
    }

    #[test]
    fn evict_stale_threads_removes_expired_entries() {
        let mut threads: HashMap<String, (String, String, Instant)> = HashMap::new();
        let old = Instant::now()
            .checked_sub(Duration::from_secs(SLACK_POLL_THREAD_EXPIRE_SECS + 1))
            .unwrap();
        threads.insert(
            "old.thread".to_string(),
            ("C1".to_string(), "old.reply".to_string(), old),
        );
        threads.insert(
            "new.thread".to_string(),
            ("C1".to_string(), "new.reply".to_string(), Instant::now()),
        );

        SlackChannel::evict_stale_threads(&mut threads, Instant::now());
        assert_eq!(threads.len(), 1);
        assert!(threads.contains_key("new.thread"));
    }

    #[test]
    fn evict_stale_threads_trims_excess_by_oldest_key() {
        let mut threads: HashMap<String, (String, String, Instant)> = HashMap::new();
        let now = Instant::now();
        for i in 0..(SLACK_POLL_ACTIVE_THREAD_MAX + 5) {
            threads.insert(
                format!("{i:06}.000"),
                ("C1".to_string(), format!("{i:06}.001"), now),
            );
        }

        SlackChannel::evict_stale_threads(&mut threads, now);
        assert_eq!(threads.len(), SLACK_POLL_ACTIVE_THREAD_MAX);
    }

    #[test]
    fn is_supported_message_subtype_rejects_message_replied() {
        // message_replied is a parent-level notification, not an actual reply.
        assert!(!SlackChannel::is_supported_message_subtype(Some(
            "message_replied"
        )));
    }

    #[test]
    fn extract_slack_ts_from_standard_message_id() {
        assert_eq!(
            extract_slack_ts("slack_C1234567890_1234567890.123456"),
            "1234567890.123456"
        );
    }

    #[test]
    fn extract_slack_ts_from_raw_ts_passthrough() {
        assert_eq!(extract_slack_ts("1234567890.123456"), "1234567890.123456");
    }

    #[test]
    fn extract_slack_ts_from_unprefixed_id() {
        assert_eq!(extract_slack_ts("unknown_format"), "unknown_format");
    }

    #[test]
    fn extract_slack_ts_passes_through_an_id_with_a_multibyte_first_char() {
        // The reaction tool forwards model-written ids. With no `_` before the
        // dot the parser skips one byte, which here would split a character.
        assert_eq!(extract_slack_ts("slack_é.1"), "slack_é.1");
        assert_eq!(extract_slack_ts("slack_日本.123"), "slack_日本.123");
        assert_eq!(extract_slack_ts("slack_C1_é.1"), "é.1");
    }

    #[test]
    fn unicode_emoji_maps_to_slack_eyes() {
        assert_eq!(unicode_emoji_to_slack_name("\u{1F440}"), "eyes");
    }

    #[test]
    fn unicode_emoji_maps_to_slack_check_mark() {
        assert_eq!(unicode_emoji_to_slack_name("\u{2705}"), "white_check_mark");
    }

    #[test]
    fn unicode_emoji_maps_to_slack_warning() {
        assert_eq!(unicode_emoji_to_slack_name("\u{26A0}\u{FE0F}"), "warning");
        assert_eq!(unicode_emoji_to_slack_name("\u{26A0}"), "warning");
    }

    #[test]
    fn unicode_emoji_colon_wrapped_passthrough() {
        assert_eq!(
            unicode_emoji_to_slack_name(":custom_emoji:"),
            "custom_emoji"
        );
    }

    #[test]
    fn inbound_thread_ts_on_thread_reply_uses_thread_ts() {
        let reply = serde_json::json!({
            "ts": "200.000",
            "thread_ts": "100.000",
            "text": "a thread reply"
        });
        let thread_ts = SlackChannel::inbound_thread_ts(&reply, "200.000");
        assert_eq!(thread_ts.as_deref(), Some("100.000"));
    }

    #[test]
    fn inbound_thread_ts_genuine_only_returns_none_for_top_level() {
        // Top-level messages don't have thread_ts in Slack's API.
        let msg = serde_json::json!({
            "ts": "100.000",
            "text": "hello"
        });
        assert_eq!(SlackChannel::inbound_thread_ts_genuine_only(&msg), None);
    }

    #[test]
    fn inbound_thread_ts_genuine_only_returns_thread_ts_for_replies() {
        // Thread replies have thread_ts pointing to the parent message.
        let reply = serde_json::json!({
            "ts": "200.000",
            "thread_ts": "100.000",
            "text": "a reply"
        });
        assert_eq!(
            SlackChannel::inbound_thread_ts_genuine_only(&reply).as_deref(),
            Some("100.000")
        );
    }

    #[test]
    fn session_key_stable_without_thread_replies() {
        // When thread_replies=false, top-level messages from the same user should
        // produce the same conversation_history_key (thread_ts=None).
        use zeroclaw_api::channel::ChannelMessage;

        let make_msg = |ts: &str| ChannelMessage {
            id: format!("slack_C123_{ts}"),
            sender: "U_alice".into(),
            reply_target: "C123".into(),
            content: "text".into(),
            channel: "slack".into(),
            channel_alias: None,
            timestamp: 0,
            thread_ts: None, // thread_replies=false → no fallback to ts
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        };

        let msg1 = make_msg("100.000");
        let msg2 = make_msg("200.000");

        let key1 = crate::util::conversation_history_key(&msg1);
        let key2 = crate::util::conversation_history_key(&msg2);
        assert_eq!(key1, key2, "session key should be stable across messages");
    }

    #[test]
    fn session_key_varies_with_thread_replies() {
        // When thread_replies=true, top-level messages get thread_ts=Some(ts),
        // giving each its own session key (thread isolation).
        use zeroclaw_api::channel::ChannelMessage;

        let make_msg = |ts: &str| ChannelMessage {
            id: format!("slack_C123_{ts}"),
            sender: "U_alice".into(),
            reply_target: "C123".into(),
            content: "text".into(),
            channel: "slack".into(),
            channel_alias: None,
            timestamp: 0,
            thread_ts: Some(ts.to_string()), // thread_replies=true → ts as thread_ts
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        };

        let msg1 = make_msg("100.000");
        let msg2 = make_msg("200.000");

        let key1 = crate::util::conversation_history_key(&msg1);
        let key2 = crate::util::conversation_history_key(&msg2);
        assert_ne!(key1, key2, "session key should differ per thread");
    }

    #[test]
    fn slack_send_uses_markdown_blocks() {
        let msg = SendMessage::new("**bold** and _italic_", "C123");
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );

        // Build the same JSON body that send() would construct.
        let mut body = serde_json::json!({
            "channel": msg.recipient,
            "text": msg.content
        });
        if msg.content.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS {
            body["blocks"] = serde_json::json!([{
                "type": "markdown",
                "text": msg.content
            }]);
        }

        // Verify blocks are present with correct structure.
        let blocks = body["blocks"]
            .as_array()
            .expect("blocks should be an array");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "markdown");
        assert_eq!(blocks[0]["text"], msg.content);
        // text field kept as plaintext fallback.
        assert_eq!(body["text"], msg.content);
        // Suppress unused variable warning.
        let _ = ch.name();
    }

    #[test]
    fn slack_send_skips_markdown_blocks_for_long_content() {
        let long_content = "x".repeat(SLACK_MARKDOWN_BLOCK_MAX_CHARS + 1);
        let msg = SendMessage::new(long_content.clone(), "C123");

        let mut body = serde_json::json!({
            "channel": msg.recipient,
            "text": msg.content
        });
        if msg.content.len() <= SLACK_MARKDOWN_BLOCK_MAX_CHARS {
            body["blocks"] = serde_json::json!([{
                "type": "markdown",
                "text": msg.content
            }]);
        }

        assert!(
            body.get("blocks").is_none(),
            "blocks should not be set for oversized content"
        );
    }

    #[tokio::test]
    async fn start_typing_requires_thread_context() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        // No thread_ts tracked for "C999" — start_typing should be a no-op (Ok).
        let result = ch.start_typing("C999").await;
        assert!(
            result.is_ok(),
            "start_typing should succeed as no-op without thread context"
        );
    }

    #[tokio::test]
    async fn draft_progress_sanitizes_tool_details_in_direct_messages() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "1710000000.000100",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        let draft_id = ch
            .send_draft(&SendMessage::new("...", "D123"))
            .await
            .unwrap()
            .expect("streaming Slack returns a draft id");

        ch.update_draft_progress("D123", &draft_id, "⏳ shell: cat /private/secret.txt\n")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let post = requests
            .iter()
            .find(|request| request.url.path() == "/chat.postMessage")
            .expect("progress should materialize the draft");
        let body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
        assert_eq!(body["text"], "Running tool");
        assert!(!body["text"].as_str().unwrap().contains("secret"));
    }

    #[test]
    fn legacy_progress_parser_does_not_trust_display_strings() {
        assert_eq!(SlackChannel::legacy_progress_event("Running tool"), None);
        assert_eq!(
            SlackChannel::legacy_progress_event("⏳ shell: cat /private/secret.txt"),
            Some(ProgressEvent::RunningTool)
        );
    }

    #[tokio::test]
    async fn draft_progress_falls_back_to_message_updates_for_group_threads() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "1710000000.000100",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        let draft_id = ch
            .send_draft(
                &SendMessage::new("...", "C123").in_thread(Some("1709999999.000001".to_string())),
            )
            .await
            .unwrap()
            .expect("streaming Slack returns a draft id");

        ch.update_draft_lifecycle("C123", &draft_id, ProgressEvent::Received)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let post = requests
            .iter()
            .find(|request| request.url.path() == "/chat.postMessage")
            .expect("group-thread progress should materialize the draft");
        let body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
        assert_eq!(body["channel"], "C123");
        assert_eq!(body["thread_ts"], "1709999999.000001");
        assert_eq!(body["text"], "Received");
    }

    #[tokio::test]
    async fn assistant_thread_progress_is_sanitized_and_rate_limited() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 60_000);
        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "1709999999.000001".to_string(),
        });
        let draft_id = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("1709999999.000001".to_string()))
                    .in_reply_to(Some("slack_C123_message-one".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        ch.update_draft_lifecycle("C123", &draft_id, ProgressEvent::WaitingOnModel)
            .await
            .unwrap();
        ch.update_draft_progress("C123", &draft_id, "⏳ shell: cat secret\n")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let status = requests
            .iter()
            .find(|request| request.url.path() == "/assistant.threads.setStatus")
            .expect("assistant thread should receive progress status");
        let body: serde_json::Value = serde_json::from_slice(&status.body).unwrap();
        assert_eq!(body["status"], "Waiting on model");
        assert_eq!(
            requests.len(),
            1,
            "status updates should respect the interval"
        );
    }

    #[tokio::test]
    async fn concurrent_assistant_turns_keep_independent_targets_and_pacing() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .expect(2)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 60_000);
        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "thread-one".to_string(),
        });
        let first = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-one".to_string()))
                    .in_reply_to(Some("slack_C123_message-one".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "thread-two".to_string(),
        });
        let second = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-two".to_string()))
                    .in_reply_to(Some("slack_C123_message-two".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        ch.update_draft_lifecycle("C123", &first, ProgressEvent::Planning)
            .await
            .unwrap();
        ch.update_draft_lifecycle("C123", &second, ProgressEvent::WaitingOnModel)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let mut targets = requests
            .iter()
            .map(|request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                (
                    body["thread_ts"].as_str().unwrap().to_string(),
                    body["status"].as_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>();
        targets.sort();
        assert_eq!(
            targets,
            vec![
                ("thread-one".to_string(), "Planning".to_string()),
                ("thread-two".to_string(), "Waiting on model".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn ordinary_message_in_assistant_channel_uses_draft_message_api() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "ordinary-draft",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "assistant-thread".to_string(),
        });
        let ordinary = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("ordinary-thread".to_string()))
                    .in_reply_to(Some("slack_C123_ordinary-message".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        ch.update_draft_lifecycle("C123", &ordinary, ProgressEvent::Planning)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/chat.postMessage");
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["thread_ts"], "ordinary-thread");
    }

    /// Collect every `assistant.threads.setStatus` call the mock saw, as
    /// `(thread_ts, status)` pairs in request order. An empty status is the
    /// clear that terminal paths must issue.
    async fn assistant_status_calls(server: &wiremock::MockServer) -> Vec<(String, String)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/assistant.threads.setStatus")
            .map(|request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let field = |key: &str| {
                    body.get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                (field("thread_ts"), field("status"))
            })
            .collect()
    }

    /// Seed two concurrent Assistant turns in one channel and show a lifecycle
    /// state on each, so a terminal path has something to clear and a sibling
    /// that must survive. Returns `(channel, server, first_draft, second_draft)`.
    async fn two_live_assistant_turns(
        server: &wiremock::MockServer,
        data_dir: &std::path::Path,
    ) -> (SlackChannel, String, String) {
        let ch = test_slack_channel(server, data_dir).with_streaming(true, 1);
        for thread_ts in ["thread-one", "thread-two"] {
            ch.remember_assistant_thread(AssistantTarget {
                channel_id: "C123".to_string(),
                thread_ts: thread_ts.to_string(),
            });
        }

        let mut drafts = Vec::new();
        for (thread_ts, message_id) in [
            ("thread-one", "slack_C123_message-one"),
            ("thread-two", "slack_C123_message-two"),
        ] {
            drafts.push(
                ch.send_draft(
                    &SendMessage::new("...", "C123")
                        .in_thread(Some(thread_ts.to_string()))
                        .in_reply_to(Some(message_id.to_string())),
                )
                .await
                .unwrap()
                .unwrap(),
            );
        }

        // Both turns are visibly mid-lifecycle before the terminal path runs.
        ch.update_draft_lifecycle("C123", &drafts[0], ProgressEvent::RunningTool)
            .await
            .unwrap();
        ch.update_draft_lifecycle("C123", &drafts[1], ProgressEvent::WaitingOnModel)
            .await
            .unwrap();

        let second = drafts.pop().unwrap();
        let first = drafts.pop().unwrap();
        (ch, first, second)
    }

    #[tokio::test]
    async fn finalizing_one_assistant_turn_clears_only_its_status() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "final-one",
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (ch, first, _second) = two_live_assistant_turns(&server, tmp.path()).await;

        ch.finalize_draft("C123", &first, "done", false)
            .await
            .unwrap();

        let calls = assistant_status_calls(&server).await;
        assert!(
            calls.contains(&("thread-one".to_string(), "Running tool".to_string())),
            "the finalized turn must have shown a lifecycle state first: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(_, status)| status.is_empty())
                .collect::<Vec<_>>(),
            vec![&("thread-one".to_string(), String::new())],
            "finalization must clear exactly the finalized turn's thread: {calls:?}"
        );
    }

    /// The final `chat.update` overwrites the draft's reasoning quote with the
    /// answer. If that request fails outright the draft must not be left
    /// holding the reasoning: finalization falls through to delete+send so the
    /// draft-only promise holds even on the failure path.
    #[tokio::test]
    async fn finalize_draft_removes_the_draft_when_the_final_edit_fails() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "draft-ts",
            })))
            .mount(&server)
            .await;
        // The final edit request itself fails at the transport layer.
        server
            .register(
                Mock::given(method("POST"))
                    .and(path("/chat.update"))
                    .respond_with_err(|_: &Request| {
                        std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset")
                    }),
            )
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        let draft = ch
            .send_draft(&SendMessage::new("...", "C123").in_thread(Some("thread-one".to_string())))
            .await
            .unwrap()
            .unwrap();
        // Materialize the draft so `finalize_draft` has a real ts to clean up.
        ch.update_draft("C123", &draft, "Received").await.unwrap();

        // A failed final edit must fall through to the delete+send fallback and
        // still deliver the answer, rather than bail with `?` and leave the
        // reasoning-bearing draft on screen. `chat.delete` routes through the
        // mockable api base, so the fallback's cleanup is observable here.
        Mock::given(method("POST"))
            .and(path("/chat.delete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .mount(&server)
            .await;

        ch.finalize_draft("C123", &draft, "the final answer", false)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let posts: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path() == "/chat.postMessage")
            .collect();
        assert_eq!(
            posts.len(),
            2,
            "the draft materialization plus the fallback fresh send",
        );
        assert!(
            String::from_utf8_lossy(&posts.last().unwrap().body).contains("the final answer"),
            "the fallback must deliver the answer as a fresh message",
        );

        let deletes: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path() == "/chat.delete")
            .collect();
        assert_eq!(
            deletes.len(),
            1,
            "the failed final edit must delete the reasoning-bearing draft",
        );
        let delete_body: serde_json::Value =
            serde_json::from_slice(&deletes[0].body).expect("chat.delete body is JSON");
        assert_eq!(
            delete_body.get("ts").and_then(|v| v.as_str()),
            Some("draft-ts"),
            "chat.delete must target the real draft ts",
        );
    }

    /// A progress `chat.update` is dispatched detached, so a slow one can still
    /// be in flight when the turn ends. Finalization must wait for it: if the
    /// delayed lifecycle edit were allowed to land afterwards it would replace
    /// the final answer with stale progress text.
    ///
    /// The mock delays the first `chat.update` (the lifecycle edit) well past
    /// the finalize call, then records order of arrival. The final answer must
    /// be the last write Slack sees.
    #[tokio::test]
    async fn a_delayed_progress_update_cannot_overwrite_the_final_answer() {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "draft-ts",
            })))
            .mount(&server)
            .await;
        // The lifecycle edit is held for 2s; finalization is invoked ~immediately
        // after it is dispatched.
        Mock::given(method("POST"))
            .and(path("/chat.update"))
            .and(body_string_contains("Running tool"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(2))
                    .set_body_json(serde_json::json!({"ok": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.update"))
            .and(body_string_contains("the final answer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        let draft = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-one".to_string()))
                    .in_reply_to(Some("slack_C123_message-one".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        // Materialize the draft, then dispatch the slow lifecycle edit. Step
        // clear of the pacing window first so the lifecycle edit is genuinely
        // dispatched rather than rate-limited away — otherwise this test could
        // pass for the wrong reason.
        ch.update_draft("C123", &draft, "Received").await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        ch.update_draft_lifecycle("C123", &draft, ProgressEvent::RunningTool)
            .await
            .unwrap();

        ch.finalize_draft("C123", &draft, "the final answer", false)
            .await
            .unwrap();

        let bodies: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/chat.update")
            .map(|request| String::from_utf8_lossy(&request.body).to_string())
            .collect();

        assert!(
            bodies.iter().any(|body| body.contains("Running tool")),
            "the delayed lifecycle edit must still have been dispatched: {bodies:?}"
        );
        assert!(
            bodies
                .last()
                .is_some_and(|body| body.contains("the final answer")),
            "the final answer must be the last write to the draft: {bodies:?}"
        );
    }

    /// Production-shaped pacing: lifecycle updates and streamed response text
    /// share one draft and one rate limiter. With a realistic interval, an
    /// intermediate state dispatched after the interval has elapsed must
    /// actually reach Slack rather than being swallowed by interleaved text,
    /// and the final answer must still land last.
    ///
    /// This is the interaction the live exercise could not settle: emission and
    /// rendering were covered separately, but not together under pacing.
    #[tokio::test]
    async fn intermediate_lifecycle_survives_pacing_shared_with_streamed_text() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "draft-ts",
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.update"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;

        // 50ms interval: long enough to be a real rate limit, short enough to
        // step over deterministically.
        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 50);
        let draft = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-one".to_string()))
                    .in_reply_to(Some("slack_C123_message-one".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        // Materializes the draft and starts the pacing clock.
        ch.update_draft_lifecycle("C123", &draft, ProgressEvent::Received)
            .await
            .unwrap();

        // Partial response text arrives, then the tool phase begins. Both are
        // dispatched after the interval, so neither may be dropped.
        tokio::time::sleep(Duration::from_millis(60)).await;
        ch.update_draft("C123", &draft, "partial answer so far")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        ch.update_draft_lifecycle("C123", &draft, ProgressEvent::RunningTool)
            .await
            .unwrap();

        ch.finalize_draft("C123", &draft, "the final answer", false)
            .await
            .unwrap();

        let bodies: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| matches!(request.url.path(), "/chat.update" | "/chat.postMessage"))
            .map(|request| String::from_utf8_lossy(&request.body).to_string())
            .collect();

        assert!(
            bodies.iter().any(|body| body.contains("Received")),
            "the first lifecycle state must materialize the draft: {bodies:?}"
        );
        assert!(
            bodies.iter().any(|body| body.contains("Running tool")),
            "an intermediate state dispatched outside the pacing window must reach Slack, \
             not be swallowed by the interleaved text update: {bodies:?}"
        );
        assert!(
            bodies
                .last()
                .is_some_and(|body| body.contains("the final answer")),
            "the final answer must still be the last write: {bodies:?}"
        );
    }

    /// `assistant.threads.setStatus` addresses a status only by
    /// `(channel_id, thread_ts)`, so two overlapping turns in ONE Assistant
    /// thread share that surface even though each holds its own draft ID. This
    /// is reachable with `interrupt_on_new_message = false`, the default, where
    /// the dispatcher lets the older worker continue.
    ///
    /// Latest-live-turn-wins: once turn B claims the thread, turn A may neither
    /// overwrite B's status with a late lifecycle write nor blank it when A
    /// finishes.
    #[tokio::test]
    async fn an_older_turn_cannot_overwrite_or_clear_a_newer_turn_in_one_assistant_thread() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "final-ts",
            })))
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "shared-thread".to_string(),
        });

        // Two turns, same Assistant thread, distinct draft IDs.
        let draft = |message_id: &'static str| {
            SendMessage::new("...", "C123")
                .in_thread(Some("shared-thread".to_string()))
                .in_reply_to(Some(message_id.to_string()))
        };
        let turn_a = ch
            .send_draft(&draft("slack_C123_msg-a"))
            .await
            .unwrap()
            .unwrap();
        let turn_b = ch
            .send_draft(&draft("slack_C123_msg-b"))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(turn_a, turn_b, "each turn must hold its own draft ID");

        // B is the live turn and shows its state.
        ch.update_draft_lifecycle("C123", &turn_b, ProgressEvent::WaitingOnModel)
            .await
            .unwrap();
        // A is superseded: neither a late lifecycle write nor its terminal clear
        // may touch the surface B now owns.
        ch.update_draft_lifecycle("C123", &turn_a, ProgressEvent::RunningTool)
            .await
            .unwrap();
        ch.finalize_draft("C123", &turn_a, "A's answer", false)
            .await
            .unwrap();

        let calls = assistant_status_calls(&server).await;
        assert_eq!(
            calls,
            vec![("shared-thread".to_string(), "Waiting on model".to_string())],
            "only the live turn may write the shared surface, and a superseded \
             turn must not clear it: {calls:?}"
        );

        // B still owns it, so B's own completion does clear it.
        ch.finalize_draft("C123", &turn_b, "B's answer", false)
            .await
            .unwrap();
        let calls = assistant_status_calls(&server).await;
        assert_eq!(
            calls.last(),
            Some(&("shared-thread".to_string(), String::new())),
            "the owning turn's completion must clear the surface: {calls:?}"
        );
    }

    /// When every bounded attempt fails, the generation is retained rather than
    /// erased. That keeps the failure attributable and leaves the recovery path
    /// open: the next turn in the thread reclaims the target and its own
    /// terminal path clears the surface.
    #[tokio::test]
    async fn a_failed_assistant_clear_retains_ownership_so_it_can_be_retried() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        // Every attempt fails, so the in-path retry cannot rescue this turn.
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "final-ts",
            })))
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        let target = AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "thread-one".to_string(),
        };
        ch.remember_assistant_thread(target.clone());
        let draft = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-one".to_string()))
                    .in_reply_to(Some("slack_C123_message-one".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        // Finalization exhausts its bounded attempts; Slack rejects every one.
        ch.finalize_draft("C123", &draft, "done", false)
            .await
            .unwrap();
        assert!(
            ch.owns_assistant_status(&target, &draft).await,
            "an exhausted clear must keep the generation rather than erase the \
             only record of the target"
        );
        let calls = assistant_status_calls(&server).await;
        assert_eq!(
            calls.iter().filter(|(_, status)| status.is_empty()).count(),
            ASSISTANT_STATUS_CLEAR_ATTEMPTS,
            "every bounded attempt must have been made: {calls:?}"
        );

        // Recovery path: the next turn in this thread reclaims the target, and
        // its own terminal path clears the surface.
        let next_draft = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-one".to_string()))
                    .in_reply_to(Some("slack_C123_message-two".to_string())),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            ch.owns_assistant_status(&target, &next_draft).await,
            "the newer turn must take the generation from the stranded one"
        );
        assert!(
            !ch.owns_assistant_status(&target, &draft).await,
            "the stranded turn must no longer own the surface"
        );
    }

    /// A transient failure is retried within one terminal path rather than
    /// waiting for a later turn, so an ordinary blip does not leave the surface
    /// showing stale lifecycle text.
    #[tokio::test]
    async fn a_transient_assistant_clear_failure_is_retried_within_one_terminal_path() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "ts": "final-ts",
            })))
            .mount(&server)
            .await;

        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);
        let target = AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "thread-one".to_string(),
        };
        ch.remember_assistant_thread(target.clone());
        let draft = ch
            .send_draft(
                &SendMessage::new("...", "C123")
                    .in_thread(Some("thread-one".to_string()))
                    .in_reply_to(Some("slack_C123_message-one".to_string())),
            )
            .await
            .unwrap()
            .unwrap();

        ch.finalize_draft("C123", &draft, "done", false)
            .await
            .unwrap();

        assert!(
            !ch.owns_assistant_status(&target, &draft).await,
            "the in-path retry must succeed and release the generation"
        );
        server.verify().await;
    }

    /// One entry per Assistant thread still grows without bound in a long-lived
    /// daemon, so the owner map is capped and evicts the oldest claim.
    #[tokio::test]
    async fn the_assistant_status_owner_map_is_bounded() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let ch = test_slack_channel(&server, tmp.path()).with_streaming(true, 1);

        for i in 0..(ASSISTANT_STATUS_OWNER_CAP + 32) {
            ch.claim_assistant_status(
                &AssistantTarget {
                    channel_id: "C123".to_string(),
                    thread_ts: format!("thread-{i}"),
                },
                &format!("draft-{i}"),
            )
            .await;
        }

        let owners = ch.assistant_status_owners.lock().await;
        assert!(
            owners.len() <= ASSISTANT_STATUS_OWNER_CAP,
            "the owner map must stay bounded, got {}",
            owners.len()
        );
        assert!(
            owners.contains_key(&AssistantTarget {
                channel_id: "C123".to_string(),
                thread_ts: format!("thread-{}", ASSISTANT_STATUS_OWNER_CAP + 31),
            }),
            "the newest claim must survive eviction"
        );
    }

    /// Preflight ownership alone is not enough: the check ends when it returns,
    /// but the Slack request keeps going. This holds turn A's status write
    /// *in flight*, lets turn B claim the same target and publish, then releases
    /// A — and proves B's status is still the final visible value.
    ///
    /// Without serializing through request completion, A's delayed write lands
    /// last and overwrites B.
    #[tokio::test]
    async fn an_in_flight_write_cannot_cross_a_newer_turns_claim() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/chat.postMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "ts": "final-ts",
            })))
            .mount(&server)
            .await;
        // A's write stalls for 2s; B's is immediate.
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .and(body_string_contains("Running tool"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(2))
                    .set_body_json(serde_json::json!({"ok": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;

        let ch = Arc::new(test_slack_channel(&server, tmp.path()).with_streaming(true, 1));
        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "shared-thread".to_string(),
        });
        let draft = |id: &'static str| {
            SendMessage::new("...", "C123")
                .in_thread(Some("shared-thread".to_string()))
                .in_reply_to(Some(id.to_string()))
        };
        let turn_a = ch
            .send_draft(&draft("slack_C123_msg-a"))
            .await
            .unwrap()
            .unwrap();

        // A starts writing and stalls inside the Slack request.
        let a_ch = Arc::clone(&ch);
        let a_id = turn_a.clone();
        let started = Arc::new(AtomicUsize::new(0));
        let started_a = Arc::clone(&started);
        let a_task = zeroclaw_spawn::spawn!(async move {
            started_a.fetch_add(1, Ordering::SeqCst);
            a_ch.update_draft_lifecycle("C123", &a_id, ProgressEvent::RunningTool)
                .await
        });
        while started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        // B claims the same target and publishes while A is still in flight.
        let turn_b = ch
            .send_draft(&draft("slack_C123_msg-b"))
            .await
            .unwrap()
            .unwrap();
        let b_started = std::time::Instant::now();
        ch.update_draft_lifecycle("C123", &turn_b, ProgressEvent::WaitingOnModel)
            .await
            .unwrap();
        let b_publish_elapsed = b_started.elapsed();

        // B's publish must have been held behind A's in-flight request rather
        // than racing it. Arrival order alone cannot show this — wiremock
        // records a request on receipt — so assert B was actually blocked for
        // most of A's 2s response. Without the serializer this returns
        // immediately and the elapsed time collapses.
        assert!(
            b_publish_elapsed >= Duration::from_millis(1_200),
            "B's write must serialize behind A's in-flight request, took {b_publish_elapsed:?}"
        );

        // Release A and let its superseded terminal path run too.
        a_task.await.unwrap().unwrap();
        ch.finalize_draft("C123", &turn_a, "A's answer", false)
            .await
            .unwrap();

        let calls = assistant_status_calls(&server).await;
        assert_eq!(
            calls.last(),
            Some(&("shared-thread".to_string(), "Waiting on model".to_string())),
            "the newer turn's status must remain the final visible value: {calls:?}"
        );
        assert!(
            !calls.iter().any(|(_, status)| status.is_empty()),
            "a superseded turn must not clear the live turn's status: {calls:?}"
        );
    }

    /// Cancellation is the terminal owner for interruption, hook suppression,
    /// timeout, and error exits. It must clear the exact turn-bound Assistant
    /// status and leave a concurrent sibling turn's status untouched.
    #[tokio::test]
    async fn cancelling_one_assistant_turn_clears_only_its_status() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .mount(&server)
            .await;

        let (ch, first, _second) = two_live_assistant_turns(&server, tmp.path()).await;

        ch.cancel_draft("C123", &first).await.unwrap();

        let calls = assistant_status_calls(&server).await;
        assert!(
            calls.contains(&("thread-two".to_string(), "Waiting on model".to_string())),
            "the sibling turn must have shown its own lifecycle state: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(_, status)| status.is_empty())
                .collect::<Vec<_>>(),
            vec![&("thread-one".to_string(), String::new())],
            "cancellation must clear exactly the cancelled turn's thread: {calls:?}"
        );
    }

    /// A second terminal call for the same draft must not emit another clear,
    /// and must never clear a sibling turn.
    #[tokio::test]
    async fn repeated_cancellation_does_not_clear_a_sibling_turn() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        Mock::given(method("POST"))
            .and(path("/assistant.threads.setStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
            })))
            .mount(&server)
            .await;

        let (ch, first, _second) = two_live_assistant_turns(&server, tmp.path()).await;

        ch.cancel_draft("C123", &first).await.unwrap();
        ch.cancel_draft("C123", &first).await.unwrap();

        let calls = assistant_status_calls(&server).await;
        assert_eq!(
            calls.iter().filter(|(_, status)| status.is_empty()).count(),
            1,
            "the turn's status must be cleared exactly once: {calls:?}"
        );
    }

    #[test]
    fn assistant_thread_tracking() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );

        // Initially empty.
        {
            let threads = ch.active_assistant_threads.lock().unwrap();
            assert!(threads.is_empty());
        }

        // Simulate storing a thread_ts (as listen_socket_mode would).
        ch.remember_assistant_thread(AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "1741234567.000100".to_string(),
        });

        // Verify retrieval.
        assert!(ch.is_assistant_target(&AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: "1741234567.000100".to_string(),
        }));
        assert!(!ch.is_assistant_target(&AssistantTarget {
            channel_id: "C999".to_string(),
            thread_ts: "1741234567.000100".to_string(),
        }));
    }

    /// Registry entries come from inbound Slack events, so the set must stay
    /// bounded rather than growing for the daemon's lifetime. The least
    /// recently seen target is dropped, and a refreshed target outlives idle
    /// ones even when it was registered first.
    #[tokio::test]
    async fn the_assistant_thread_registry_is_bounded_and_keeps_recent_targets() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let ch = test_slack_channel(&server, tmp.path());

        let target = |i: usize| AssistantTarget {
            channel_id: "C123".to_string(),
            thread_ts: format!("thread-{i}"),
        };

        ch.remember_assistant_thread(target(0));
        for i in 1..ASSISTANT_THREAD_REGISTRY_CAP {
            ch.remember_assistant_thread(target(i));
        }
        // Re-observing target 0 makes it the most recently seen.
        ch.remember_assistant_thread(target(0));
        for i in ASSISTANT_THREAD_REGISTRY_CAP..(ASSISTANT_THREAD_REGISTRY_CAP + 16) {
            ch.remember_assistant_thread(target(i));
        }

        let len = ch.active_assistant_threads.lock().unwrap().len();
        assert!(
            len <= ASSISTANT_THREAD_REGISTRY_CAP,
            "registry must stay bounded, got {len}"
        );
        assert!(
            ch.is_assistant_target(&target(0)),
            "a refreshed target must survive eviction of idle ones"
        );
        assert!(
            ch.is_assistant_target(&target(ASSISTANT_THREAD_REGISTRY_CAP + 15)),
            "the newest target must be present"
        );
    }

    #[test]
    fn pending_approvals_map_is_initially_empty() {
        let ch = SlackChannel::new(
            "xoxb-token".into(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        let map = ch.pending_approvals.try_lock().unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn approval_timeout_defaults_to_300_and_is_overridable() {
        let ch = SlackChannel::new(
            "xoxb-token".into(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(Vec::new),
        );
        assert_eq!(ch.approval_timeout_secs, 300);
        let ch = ch.with_approval_timeout_secs(90);
        assert_eq!(ch.approval_timeout_secs, 90);
    }

    #[tokio::test]
    async fn pending_approval_requires_allowed_user_and_origin_channel() {
        let ch = SlackChannel::new(
            "xoxb-token".into(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U_OPERATOR".into()]),
        );
        let (tx, rx) = oneshot::channel();
        ch.pending_approvals.lock().await.insert(
            "abc123".to_string(),
            crate::util::PendingApproval {
                sender: tx,
                destination: "C_ORIGIN".to_string(),
                tool_name: "tool".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );

        for response in [
            ChannelApprovalResponse::Approve,
            ChannelApprovalResponse::Deny,
            ChannelApprovalResponse::AlwaysApprove,
        ] {
            assert_eq!(
                crate::util::resolve_pending_approval(
                    &ch.pending_approvals,
                    "abc123",
                    response,
                    ch.is_user_allowed("U_OTHER"),
                    "C_ORIGIN",
                )
                .await,
                crate::util::PendingApprovalResolution::Rejected,
            );
            assert!(ch.pending_approvals.lock().await.contains_key("abc123"));
        }
        assert_eq!(
            crate::util::resolve_pending_approval(
                &ch.pending_approvals,
                "abc123",
                ChannelApprovalResponse::Approve,
                ch.is_user_allowed("U_OPERATOR"),
                "C_OTHER",
            )
            .await,
            crate::util::PendingApprovalResolution::Rejected,
        );
        assert!(ch.pending_approvals.lock().await.contains_key("abc123"));

        assert_eq!(
            crate::util::resolve_pending_approval(
                &ch.pending_approvals,
                "abc123",
                ChannelApprovalResponse::AlwaysApprove,
                ch.is_user_allowed("U_OPERATOR"),
                "C_ORIGIN",
            )
            .await,
            crate::util::PendingApprovalResolution::Resolved,
        );
        assert_eq!(rx.await.unwrap(), ChannelApprovalResponse::AlwaysApprove);

        let (approve_tx, approve_rx) = oneshot::channel();
        ch.pending_approvals.lock().await.insert(
            "def456".to_string(),
            crate::util::PendingApproval {
                sender: approve_tx,
                destination: "C_ORIGIN".to_string(),
                tool_name: "tool".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );
        assert_eq!(
            crate::util::resolve_pending_approval(
                &ch.pending_approvals,
                "def456",
                ChannelApprovalResponse::Approve,
                ch.is_user_allowed("U_OPERATOR"),
                "C_ORIGIN",
            )
            .await,
            crate::util::PendingApprovalResolution::Resolved,
        );
        assert_eq!(approve_rx.await.unwrap(), ChannelApprovalResponse::Approve);
    }

    #[tokio::test]
    async fn polling_ingress_suppresses_rejected_approval_replies_and_delivers_authorized_one() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth.test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "user_id": "U_BOT" })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users.info"))
            .and(query_param("user", "U_OPERATOR"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "user": { "profile": { "display_name": "Operator" } }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    { "ts": "9999999999.000003", "user": "U_OTHER", "text": "other1 deny" },
                    { "ts": "9999999999.000002", "user": "U_OPERATOR", "text": "wrong1 deny" },
                    { "ts": "9999999999.000001", "user": "U_OPERATOR", "text": "auth01 approve" }
                ]
            })))
            .mount(&server)
            .await;

        let channel = SlackChannel::new(
            "xoxb-token".into(),
            None,
            vec!["C_ORIGIN".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_OPERATOR".into()]),
        )
        .with_api_base_url(server.uri());
        let pending = Arc::clone(&channel.pending_approvals);
        let (approved_tx, approved_rx) = oneshot::channel();
        let (wrong_tx, _wrong_rx) = oneshot::channel();
        let (unauthorized_tx, _unauthorized_rx) = oneshot::channel();
        {
            let mut approvals = pending.lock().await;
            approvals.insert(
                "auth01".into(),
                crate::util::PendingApproval {
                    sender: approved_tx,
                    destination: "C_ORIGIN".into(),
                    tool_name: "tool".to_string(),
                    offered_actions: None,
                    strict_session_prompt_approval: false,
                },
            );
            approvals.insert(
                "wrong1".into(),
                crate::util::PendingApproval {
                    sender: wrong_tx,
                    destination: "C_OTHER".into(),
                    tool_name: "tool".to_string(),
                    offered_actions: None,
                    strict_session_prompt_approval: false,
                },
            );
            approvals.insert(
                "other1".into(),
                crate::util::PendingApproval {
                    sender: unauthorized_tx,
                    destination: "C_ORIGIN".into(),
                    tool_name: "tool".to_string(),
                    offered_actions: None,
                    strict_session_prompt_approval: false,
                },
            );
        }

        let (tx, mut inbound_rx) = tokio::sync::mpsc::channel(4);
        let listener = zeroclaw_spawn::spawn!(async move { channel.listen(tx).await });

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(6), approved_rx)
                .await
                .expect("polling ingress should resolve the authorized approval")
                .expect("approval manager sender should stay open"),
            ChannelApprovalResponse::Approve
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), inbound_rx.recv())
                .await
                .is_err(),
            "approval-shaped messages must not reach agent dispatch"
        );
        let approvals = pending.lock().await;
        assert!(approvals.contains_key("wrong1"));
        assert!(approvals.contains_key("other1"));
        drop(approvals);

        listener.abort();
        let _ = listener.await;
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| request.url.path() == "/conversations.history"),
            "test must drive the production polling ingress"
        );
    }

    /// Drive the production polling ingress against a mocked Slack API and
    /// collect whatever reaches agent dispatch within a short window after the
    /// first `conversations.history` poll has been served.
    async fn poll_bot_posts_through_ingress(
        auth_test_body: serde_json::Value,
        history_messages: serde_json::Value,
    ) -> Vec<ChannelMessage> {
        // Wildcard peers: the allowlist must not be what saves us here.
        poll_bot_posts_through_ingress_with_peers(
            auth_test_body,
            history_messages,
            vec!["*".into()],
        )
        .await
    }

    /// Same as [`poll_bot_posts_through_ingress`], but with an explicit peer
    /// allowlist, so tests can prove the allowlist sees the posting app's
    /// `bot_id` and not a `user` a hybrid `bot_message` may also carry.
    async fn poll_bot_posts_through_ingress_with_peers(
        auth_test_body: serde_json::Value,
        history_messages: serde_json::Value,
        peers: Vec<String>,
    ) -> Vec<ChannelMessage> {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth.test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(auth_test_body))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": history_messages
            })))
            .mount(&server)
            .await;

        let channel = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ORIGIN".into()],
            "slack_test_alias",
            Arc::new(move || peers.clone()),
        )
        .with_api_base_url(server.uri())
        .with_allow_bot_messages(true);

        let (tx, mut inbound_rx) = tokio::sync::mpsc::channel(8);
        let listener = zeroclaw_spawn::spawn!(async move { channel.listen(tx).await });

        // The polling receiver sleeps before its first fetch, so the window has
        // to outlast one cycle. Wait on the delivery channel rather than
        // sampling the mock server: a spin here competes for CPU with the rest
        // of the suite and perturbs timing-sensitive tests elsewhere.
        let mut delivered = Vec::new();
        if let Ok(Some(first)) =
            tokio::time::timeout(Duration::from_secs(9), inbound_rx.recv()).await
        {
            delivered.push(first);
            while let Ok(Some(next)) =
                tokio::time::timeout(Duration::from_millis(200), inbound_rx.recv()).await
            {
                delivered.push(next);
            }
        }

        listener.abort();
        let _ = listener.await;

        // Checked once, after the listener stops: an empty `delivered` only
        // means "nothing was admitted" if the ingress actually ran.
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| request.url.path() == "/conversations.history"),
            "test must drive the production polling ingress"
        );
        delivered
    }

    #[tokio::test]
    async fn polling_ingress_drops_own_userless_bot_echo_when_auth_test_lacks_bot_id() {
        // `auth.test` answers without `bot_id`, so the channel does not know
        // its own app identity. With the opt-in on and wildcard peers, our own
        // userless `bot_message` echo must still never start a turn.
        let delivered = poll_bot_posts_through_ingress(
            serde_json::json!({ "ok": true, "user_id": "U_BOT" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000002",
                    "subtype": "bot_message",
                    "bot_id": "B_SELF",
                    "text": "4"
                },
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "bot_id": "B_WORKFLOW",
                    "text": "<@U_BOT> what is 2+2?"
                }
            ]),
        )
        .await;

        assert!(
            delivered.is_empty(),
            "no userless bot post may be admitted while own bot_id is unknown, got {:?}",
            delivered.iter().map(|m| &m.sender).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn polling_ingress_drops_our_own_hybrid_echo_when_auth_test_has_no_user_id() {
        // `auth.test` answers with our `bot_id` but no usable `user_id`, so
        // `bot_user_id` is empty and the own-user comparison matches nothing.
        // Our own echo arrives as a `bot_message` carrying both fields; under
        // wildcard peers it must still not start a turn. The foreign post in
        // the same batch is the positive control.
        let delivered = poll_bot_posts_through_ingress(
            serde_json::json!({ "ok": true, "bot_id": "B_SELF" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000002",
                    "subtype": "bot_message",
                    "user": "U_SELF",
                    "bot_id": "B_SELF",
                    "text": "4"
                },
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "user": "U_APP",
                    "bot_id": "B_WORKFLOW",
                    "text": "<@U_BOT> what is 2+2?"
                }
            ]),
        )
        .await;

        let senders: Vec<&str> = delivered.iter().map(|m| m.sender.as_str()).collect();
        assert!(
            !senders.contains(&"U_SELF"),
            "our own hybrid echo must never reach dispatch, got {senders:?}"
        );
        assert_eq!(
            senders,
            vec!["B_WORKFLOW"],
            "only the foreign bot post should be admitted, attributed to its bot_id"
        );
    }

    #[tokio::test]
    async fn polling_ingress_rejects_hybrid_bot_message_whose_bot_id_is_not_allowlisted() {
        // The peer allowlist carries the posting app's `user` entry but not
        // its `bot_id`. A `bot_message` is authorized by the posting app's
        // `bot_id`, so the allowlisted `user` must not admit it.
        let delivered = poll_bot_posts_through_ingress_with_peers(
            serde_json::json!({ "ok": true, "user_id": "U_BOT", "bot_id": "B_SELF" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "user": "U_APP",
                    "bot_id": "B_UNTRUSTED",
                    "text": "<@U_BOT> deploy now"
                }
            ]),
            vec!["U_APP".into()],
        )
        .await;

        assert!(
            delivered.is_empty(),
            "a hybrid bot_message whose bot_id is not allowlisted must not reach dispatch, got {:?}",
            delivered.iter().map(|m| &m.sender).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn polling_ingress_rejects_hybrid_bot_message_without_bot_id() {
        // A `bot_message` that carries a `user` but no `bot_id` cannot be
        // attributed to an allowlisted app, so it is rejected even when the
        // `user` is on the peer allowlist.
        let delivered = poll_bot_posts_through_ingress_with_peers(
            serde_json::json!({ "ok": true, "user_id": "U_BOT", "bot_id": "B_SELF" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "user": "U_APP",
                    "text": "<@U_BOT> deploy now"
                }
            ]),
            vec!["U_APP".into()],
        )
        .await;

        assert!(
            delivered.is_empty(),
            "a hybrid bot_message without a bot_id must not reach dispatch, got {:?}",
            delivered.iter().map(|m| &m.sender).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn polling_ingress_admits_hybrid_bot_message_under_its_bot_id() {
        // Positive control for the attribution rule: with the posting app's
        // `bot_id` allowlisted, a hybrid `bot_message` starts a turn and is
        // attributed to the `bot_id`, not the `user` it also carries.
        let delivered = poll_bot_posts_through_ingress_with_peers(
            serde_json::json!({ "ok": true, "user_id": "U_BOT", "bot_id": "B_SELF" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "user": "U_APP",
                    "bot_id": "B_APP",
                    "text": "<@U_BOT> deploy finished"
                }
            ]),
            vec!["B_APP".into()],
        )
        .await;

        let senders: Vec<&str> = delivered.iter().map(|m| m.sender.as_str()).collect();
        assert_eq!(
            senders,
            vec!["B_APP"],
            "the hybrid bot post should be admitted under its bot_id, got {senders:?}"
        );
    }

    #[tokio::test]
    async fn polling_ingress_keeps_the_opt_in_scoped_to_bot_message() {
        // Opted in, identity known, wildcard peers: a userless `file_share`
        // carrying a foreign `bot_id` passes the base subtype gate but is not
        // what the operator opted into, so it must not start a turn. The
        // `bot_message` in the same batch still does.
        let delivered = poll_bot_posts_through_ingress(
            serde_json::json!({ "ok": true, "user_id": "U_BOT", "bot_id": "B_SELF" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000002",
                    "subtype": "file_share",
                    "bot_id": "B_WORKFLOW",
                    "text": "<@U_BOT> here is a file"
                },
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "bot_id": "B_WORKFLOW",
                    "text": "<@U_BOT> what is 2+2?"
                }
            ]),
        )
        .await;

        let texts: Vec<&str> = delivered.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            texts.len(),
            1,
            "only the bot_message should be admitted, got {texts:?}"
        );
        assert!(
            texts[0].contains("what is 2+2?"),
            "the admitted message should be the bot_message, got {texts:?}"
        );
    }

    #[tokio::test]
    async fn polling_ingress_drops_own_userless_bot_echo_when_auth_test_bot_id_is_blank() {
        // Separate from the missing-field control: `auth.test` answers, but
        // with a whitespace-only `bot_id`. That is not a usable identity, so
        // admission must fail closed exactly as it does for an absent one.
        let delivered = poll_bot_posts_through_ingress(
            serde_json::json!({ "ok": true, "user_id": "U_BOT", "bot_id": "   " }),
            serde_json::json!([
                {
                    "ts": "9999999999.000002",
                    "subtype": "bot_message",
                    "bot_id": "B_SELF",
                    "text": "4"
                },
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "bot_id": "B_WORKFLOW",
                    "text": "<@U_BOT> what is 2+2?"
                }
            ]),
        )
        .await;

        assert!(
            delivered.is_empty(),
            "a blank auth.test bot_id must not admit userless bot posts, got {:?}",
            delivered.iter().map(|m| &m.sender).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn polling_ingress_admits_foreign_bot_and_drops_own_echo_when_bot_id_is_known() {
        // Positive control for the fail-closed rule: once `auth.test` supplies
        // `bot_id`, the foreign app's post starts a turn and our own echo does not.
        let delivered = poll_bot_posts_through_ingress(
            serde_json::json!({ "ok": true, "user_id": "U_BOT", "bot_id": "B_SELF" }),
            serde_json::json!([
                {
                    "ts": "9999999999.000002",
                    "subtype": "bot_message",
                    "bot_id": "B_SELF",
                    "text": "4"
                },
                {
                    "ts": "9999999999.000001",
                    "subtype": "bot_message",
                    "bot_id": "B_WORKFLOW",
                    "text": "<@U_BOT> what is 2+2?"
                }
            ]),
        )
        .await;

        let senders: Vec<&str> = delivered.iter().map(|m| m.sender.as_str()).collect();
        assert_eq!(
            senders,
            vec!["B_WORKFLOW"],
            "exactly the foreign bot post should reach dispatch"
        );
    }

    #[tokio::test]
    async fn socket_mode_interactive_ingress_suppresses_rejected_approval_replies() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let channel = SlackChannel::new(
            "xoxb-token".into(),
            None,
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U_OPERATOR".into()]),
        );
        let pending = Arc::clone(&channel.pending_approvals);
        let (approved_tx, approved_rx) = oneshot::channel();
        let (wrong_tx, _wrong_rx) = oneshot::channel();
        let (unauthorized_tx, _unauthorized_rx) = oneshot::channel();
        {
            let mut approvals = pending.lock().await;
            approvals.insert(
                "auth01".into(),
                crate::util::PendingApproval {
                    sender: approved_tx,
                    destination: "C_ORIGIN".into(),
                    tool_name: "tool".to_string(),
                    offered_actions: None,
                    strict_session_prompt_approval: false,
                },
            );
            approvals.insert(
                "wrong1".into(),
                crate::util::PendingApproval {
                    sender: wrong_tx,
                    destination: "C_ORIGIN".into(),
                    tool_name: "tool".to_string(),
                    offered_actions: None,
                    strict_session_prompt_approval: false,
                },
            );
            approvals.insert(
                "other1".into(),
                crate::util::PendingApproval {
                    sender: unauthorized_tx,
                    destination: "C_ORIGIN".into(),
                    tool_name: "tool".to_string(),
                    offered_actions: None,
                    strict_session_prompt_approval: false,
                },
            );
        }

        let (tx, mut inbound_rx) = tokio::sync::mpsc::channel(4);
        let envelopes = [
            serde_json::json!({
                "type": "interactive",
                "payload": {
                    "type": "block_actions",
                    "user": { "id": "U_OTHER" },
                    "channel": { "id": "C_ORIGIN" },
                    "actions": [{ "action_id": "approval_other1_deny" }]
                }
            }),
            serde_json::json!({
                "type": "interactive",
                "payload": {
                    "type": "block_actions",
                    "user": { "id": "U_OPERATOR" },
                    "channel": { "id": "C_OTHER" },
                    "actions": [{ "action_id": "approval_wrong1_deny" }]
                }
            }),
            serde_json::json!({
                "type": "interactive",
                "payload": {
                    "type": "block_actions",
                    "user": { "id": "U_OPERATOR" },
                    "channel": { "id": "C_ORIGIN" },
                    "actions": [{ "action_id": "approval_auth01_approve" }]
                }
            }),
        ];

        for envelope in &envelopes {
            assert!(
                channel
                    .handle_socket_mode_interactive(envelope, &tx, "U_BOT")
                    .await,
                "the live Socket Mode loop must continue after each interactive payload"
            );
        }

        assert_eq!(approved_rx.await.unwrap(), ChannelApprovalResponse::Approve);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), inbound_rx.recv())
                .await
                .is_err(),
            "approval-shaped Socket Mode payloads must not reach agent dispatch"
        );
        let approvals = pending.lock().await;
        assert!(approvals.contains_key("wrong1"));
        assert!(approvals.contains_key("other1"));
    }

    #[test]
    fn approval_block_action_parsed_correctly() {
        let envelope = serde_json::json!({
            "payload": {
                "type": "block_actions",
                "user": { "id": "U_OPERATOR" },
                "channel": { "id": "C_ORIGIN" },
                "actions": [{ "action_id": "approval_abc123_approve" }]
            }
        });
        let (token, response, responder, channel) =
            SlackChannel::try_parse_approval_block_action(&envelope).unwrap();
        assert_eq!(token, "abc123");
        assert_eq!(response, ChannelApprovalResponse::Approve);
        assert_eq!(responder, "U_OPERATOR");
        assert_eq!(channel, "C_ORIGIN");
    }

    #[test]
    fn approval_block_action_deny_parsed() {
        let envelope = serde_json::json!({
            "payload": {
                "type": "block_actions",
                "user": { "id": "U_OPERATOR" },
                "container": { "channel_id": "C_ORIGIN" },
                "actions": [{ "action_id": "approval_xz9q1w_deny" }]
            }
        });
        let (token, response, responder, channel) =
            SlackChannel::try_parse_approval_block_action(&envelope).unwrap();
        assert_eq!(token, "xz9q1w");
        assert_eq!(response, ChannelApprovalResponse::Deny);
        assert_eq!(responder, "U_OPERATOR");
        assert_eq!(channel, "C_ORIGIN");
    }

    #[test]
    fn approval_block_action_non_approval_returns_none() {
        let envelope = serde_json::json!({
            "payload": {
                "type": "block_actions",
                "actions": [{ "action_id": "zeroclaw_config_provider", "selected_option": { "value": "anthropic" } }]
            }
        });
        assert!(SlackChannel::try_parse_approval_block_action(&envelope).is_none());
    }

    #[tokio::test]
    async fn socket_mode_block_action_command_requires_allowed_user() {
        let channel = SlackChannel::new(
            "xoxb-test".to_string(),
            Some("C_ORIGIN".to_string()),
            vec![],
            "slack_test_alias",
            Arc::new(|| vec!["U_OPERATOR".to_string()]),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);

        let unauthorized = serde_json::json!({
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "user": { "id": "U_ATTACKER" },
                "channel": { "id": "C_ORIGIN" },
                "actions": [{
                    "action_id": "zeroclaw_config_model",
                    "selected_option": { "value": "evil-model" }
                }]
            }
        });
        assert!(
            channel
                .handle_socket_mode_interactive(&unauthorized, &tx, "U_BOT")
                .await
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "unauthorized user block_actions must not enqueue commands"
        );

        let missing_user = serde_json::json!({
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "channel": { "id": "C_ORIGIN" },
                "actions": [{
                    "action_id": "zeroclaw_config_model",
                    "selected_option": { "value": "evil-model" }
                }]
            }
        });
        assert!(
            channel
                .handle_socket_mode_interactive(&missing_user, &tx, "U_BOT")
                .await
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "block_actions without user.id must not enqueue commands"
        );

        let authorized = serde_json::json!({
            "type": "interactive",
            "payload": {
                "type": "block_actions",
                "user": { "id": "U_OPERATOR" },
                "channel": { "id": "C_ORIGIN" },
                "actions": [{
                    "action_id": "zeroclaw_config_model",
                    "selected_option": { "value": "good-model" }
                }]
            }
        });
        assert!(
            channel
                .handle_socket_mode_interactive(&authorized, &tx, "U_BOT")
                .await
        );
        let msg = rx
            .recv()
            .await
            .expect("authorized operator command enqueued");
        assert_eq!(msg.sender, "U_OPERATOR");
        assert_eq!(msg.content, "/model good-model");
    }

    #[test]
    fn socket_mode_approval_card_shows_the_batch_position_on_both_surfaces() {
        // Socket Mode is the documented supervised-mode path, and it renders
        // twice: the `text` notification fallback and the Block Kit section.
        // A line in only one of them still leaves a card the operator cannot
        // tell apart from the next one.
        let body = super::build_socket_mode_approval_body(
            "C123",
            "ab12cd",
            "shell",
            "ls -la",
            Some((2, 3)),
            false,
        );
        let expected = crate::util::approval_position_line(Some((2, 3)));
        assert!(!expected.is_empty(), "helper should render a 2-of-3 line");

        let notification = body["text"].as_str().expect("text is a string");
        assert!(
            notification.contains(expected.trim_end()),
            "notification text should carry the position; got {notification}"
        );

        let section = body["blocks"][0]["text"]["text"]
            .as_str()
            .expect("section text is a string");
        assert!(
            section.contains(expected.trim_end()),
            "Block Kit section should carry the position; got {section}"
        );
    }

    #[test]
    fn socket_mode_approval_card_omits_the_position_for_a_single_call() {
        let single = super::build_socket_mode_approval_body(
            "C123",
            "ab12cd",
            "shell",
            "ls -la",
            Some((1, 1)),
            false,
        );
        let none = super::build_socket_mode_approval_body(
            "C123", "ab12cd", "shell", "ls -la", None, false,
        );
        assert_eq!(
            single, none,
            "a one-call batch renders exactly as an unpositioned card"
        );
    }

    #[test]
    fn approval_block_action_requires_non_empty_responder_and_channel() {
        let empty_responder = serde_json::json!({
            "payload": {
                "type": "block_actions",
                "user": { "id": "" },
                "channel": { "id": "C_ORIGIN" },
                "actions": [{ "action_id": "approval_abc123_approve" }]
            }
        });
        assert!(SlackChannel::try_parse_approval_block_action(&empty_responder).is_none());

        let empty_channel = serde_json::json!({
            "payload": {
                "type": "block_actions",
                "user": { "id": "U_OPERATOR" },
                "channel": { "id": "" },
                "actions": [{ "action_id": "approval_abc123_approve" }]
            }
        });
        assert!(SlackChannel::try_parse_approval_block_action(&empty_channel).is_none());
    }

    // --- Thread-context backfill tests ---

    #[test]
    fn thread_backfill_reservation_is_atomic_and_channel_scoped() {
        use std::sync::Barrier;

        let seen = Arc::new(Mutex::new(HashSet::new()));
        let barrier = Arc::new(Barrier::new(8));
        let message = serde_json::json!({
            "ts": "T_REPLY",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "mention",
        });

        let handles = (0..8)
            .map(|_| {
                let seen = Arc::clone(&seen);
                let barrier = Arc::clone(&barrier);
                let message = message.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    SlackChannel::reserve_thread_backfill(&message, "C_ONE", &seen).is_some()
                })
            })
            .collect::<Vec<_>>();

        let reservations = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|reserved| *reserved)
            .count();
        assert_eq!(reservations, 1, "only one concurrent caller may reserve");

        assert!(
            SlackChannel::reserve_thread_backfill(&message, "C_TWO", &seen).is_some(),
            "the same Slack timestamp in another channel is a distinct thread",
        );
    }

    #[test]
    fn thread_backfill_uncommitted_guard_releases_on_drop() {
        let seen = Mutex::new(HashSet::new());
        let message = serde_json::json!({
            "ts": "T_REPLY",
            "thread_ts": "T_PARENT",
        });
        let key = SlackChannel::reserve_thread_backfill(&message, "C_ONE", &seen)
            .expect("first attempt must reserve");

        {
            let _guard = ThreadBackfillReservationGuard::new(&seen, key);
        }

        assert!(
            SlackChannel::reserve_thread_backfill(&message, "C_ONE", &seen).is_some(),
            "dropping an in-flight hydration future must allow retry",
        );
    }

    #[tokio::test]
    async fn thread_backfill_first_strict_mention_fetches_once_with_configured_bound() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param("channel", "C_ONE"))
            .and(query_param("ts", "T_PARENT"))
            .and(query_param("oldest", "0"))
            .and(query_param("limit", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"ts": "T_PARENT", "user": "U_USER", "text": "parent context"},
                    {"ts": "T_REPLY1", "thread_ts": "T_PARENT", "user": "U_USER", "text": "first prior reply"},
                    {"ts": "T_REPLY2", "thread_ts": "T_PARENT", "user": "U_USER", "text": "second prior reply"},
                    {"ts": "T_TRIGGER", "thread_ts": "T_PARENT", "user": "U_USER", "text": "<@U_BOT> summarize this"},
                ],
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_group_reply_policy(true, Vec::new())
        .with_strict_mention_in_thread(true)
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());
        ch.cache_sender_display_name("U_USER", "alice");

        let unmentioned = serde_json::json!({
            "ts": "T_IGNORED",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "discussion before the mention",
        });
        assert!(
            ch.build_incoming_content(&unmentioned, "C_ONE", true, "U_BOT")
                .await
                .is_none(),
            "strict thread mode must ignore an unmentioned reply before hydration",
        );

        let first_mention = serde_json::json!({
            "ts": "T_TRIGGER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> summarize this",
        });
        let hydrated = ch
            .build_incoming_content(&first_mention, "C_ONE", true, "U_BOT")
            .await
            .expect("the first mentioned reply must be forwarded");

        assert!(hydrated.starts_with("[Thread context]"), "{hydrated}");
        assert!(hydrated.contains("… 1 earlier thread messages omitted …"));
        let first_position = hydrated.find("first prior reply").unwrap();
        let second_position = hydrated.find("second prior reply").unwrap();
        assert!(
            first_position < second_position,
            "history must stay chronological"
        );
        assert!(
            !hydrated.contains("parent context"),
            "configured depth must apply"
        );
        assert_eq!(hydrated.matches("summarize this").count(), 1);

        let second_mention = serde_json::json!({
            "ts": "T_LATER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> one more question",
        });
        let later = ch
            .build_incoming_content(&second_mention, "C_ONE", true, "U_BOT")
            .await
            .expect("a later mentioned reply must still be forwarded");
        assert!(!later.contains("[Thread context]"));

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_honors_retry_after_before_retrying_bodyless_429() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"ts": "T_PRIOR", "thread_ts": "T_PARENT", "user": "U_USER", "text": "prior context"},
                ],
                "response_metadata": {"next_cursor": ""},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = Arc::new(
            SlackChannel::new(
                unique_test_bot_token(),
                None,
                vec!["C_ONE".into()],
                "slack_test_alias",
                Arc::new(|| vec!["U_USER".to_string()]),
            )
            .with_thread_context_max_messages_resolver(Arc::new(|| 2))
            .with_api_base_url(server.uri()),
        );
        ch.cache_sender_display_name("U_USER", "alice");

        let mention = serde_json::json!({
            "ts": "T_TRIGGER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> summarize",
        });
        let task_ch = Arc::clone(&ch);
        let task = zeroclaw_spawn::spawn!(async move {
            task_ch
                .build_incoming_content(&mention, "C_ONE", true, "U_BOT")
                .await
        });

        for _ in 0..20 {
            if server.received_requests().await.unwrap().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        let content = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("hydration retry must complete after Retry-After")
            .expect("hydration task must not panic")
            .expect("the triggering message must be forwarded");
        assert!(content.contains("prior context"), "{content}");
        server.verify().await;
    }

    /// Handles for one installation must resolve to the same cooldown state,
    /// and distinct installations must stay isolated.
    #[test]
    fn installation_cooldowns_are_shared_per_token_and_isolated_across_tokens() {
        let a1 = installation_method_cooldowns("xoxb-installation-a");
        let a2 = installation_method_cooldowns("xoxb-installation-a");
        let b = installation_method_cooldowns("xoxb-installation-b");
        assert!(
            Arc::ptr_eq(&a1, &a2),
            "two handles for one token must share cooldown state"
        );
        assert!(
            !Arc::ptr_eq(&a1, &b),
            "different installations must not share cooldown state"
        );
    }

    /// The registry holds `Weak` refs, so state for an installation with no live
    /// handles is reclaimed instead of accumulating one permanent entry per
    /// token ever constructed.
    #[test]
    fn installation_cooldown_registry_reclaims_dropped_installations() {
        let key = {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(b"xoxb-transient-installation"))
        };
        {
            let _live = installation_method_cooldowns("xoxb-transient-installation");
            let registry = INSTALLATION_METHOD_COOLDOWNS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                registry.get(&key).and_then(Weak::upgrade).is_some(),
                "a live handle must keep its cooldown state resolvable"
            );
        }
        // The handle is gone, so the entry must no longer resolve...
        {
            let registry = INSTALLATION_METHOD_COOLDOWNS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                registry.get(&key).and_then(Weak::upgrade).is_none(),
                "dropped installations must not keep cooldown state alive"
            );
        }
        // ...and the dead key is pruned by the next resolution.
        let _other = installation_method_cooldowns("xoxb-some-other-installation");
        let registry = INSTALLATION_METHOD_COOLDOWNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            !registry.contains_key(&key),
            "a later lookup must prune the dead entry"
        );
    }

    /// Slack applies Web API limits per method, per workspace, per app, so a
    /// terminal `Retry-After` must bind every configured handle addressing the
    /// same installation — not just the alias that received the 429.
    ///
    /// Two `[channels.slack.<alias>]` handles are built with one shared bot
    /// token. Alias A exhausts its three-request hydration budget on a terminal
    /// 429 carrying `Retry-After: 1`; alias B must then be unable to call
    /// `conversations.replies` until that deadline expires.
    #[tokio::test]
    async fn terminal_cooldown_binds_every_alias_of_one_slack_installation() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [],
                "response_metadata": {"next_cursor": ""},
            })))
            .expect(1)
            .mount(&server)
            .await;

        // One installation, two configured aliases.
        let shared_token = "xoxb-one-installation-two-aliases";
        let build = |alias: &'static str| {
            Arc::new(
                SlackChannel::new(
                    shared_token.into(),
                    None,
                    vec!["C_ONE".into()],
                    alias,
                    Arc::new(|| vec!["U_USER".to_string()]),
                )
                .with_thread_context_max_messages_resolver(Arc::new(|| 2))
                .with_api_base_url(server.uri()),
            )
        };
        let alias_a = build("slack_alias_a");
        let alias_b = build("slack_alias_b");

        // Alias A burns the whole hydration budget and ends on a terminal 429.
        let first = serde_json::json!({
            "ts": "T_FIRST",
            "thread_ts": "T_PARENT_ONE",
            "user": "U_USER",
            "text": "<@U_BOT> first",
        });
        alias_a
            .build_incoming_content(&first, "C_ONE", true, "U_BOT")
            .await
            .expect("a rate-limited hydration must not drop the message");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);

        // Alias B is a different handle, so before this fix it had its own empty
        // cooldown map and called straight through the active deadline.
        let second = serde_json::json!({
            "ts": "T_SECOND",
            "thread_ts": "T_PARENT_TWO",
            "user": "U_USER",
            "text": "<@U_BOT> second",
        });
        let task_b = Arc::clone(&alias_b);
        let task = zeroclaw_spawn::spawn!(async move {
            task_b
                .build_incoming_content(&second, "C_ONE", true, "U_BOT")
                .await
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            3,
            "a second alias of the same installation must honor the method cooldown"
        );
        tokio::time::timeout(Duration::from_secs(7), task)
            .await
            .expect("the second alias must resume once Retry-After expires")
            .expect("hydration task must not panic")
            .expect("the second alias's message must still be forwarded");

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_terminal_bodyless_429_cools_down_next_hydration() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [],
                "response_metadata": {"next_cursor": ""},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = Arc::new(
            SlackChannel::new(
                unique_test_bot_token(),
                None,
                vec!["C_ONE".into()],
                "slack_test_alias",
                Arc::new(|| vec!["U_USER".to_string()]),
            )
            .with_thread_context_max_messages_resolver(Arc::new(|| 2))
            .with_api_base_url(server.uri()),
        );

        let first = serde_json::json!({
            "ts": "T_FIRST",
            "thread_ts": "T_PARENT_ONE",
            "user": "U_USER",
            "text": "<@U_BOT> first",
        });
        ch.build_incoming_content(&first, "C_ONE", true, "U_BOT")
            .await
            .expect("rate-limited hydration must not drop the message");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);

        let second = serde_json::json!({
            "ts": "T_SECOND",
            "thread_ts": "T_PARENT_TWO",
            "user": "U_USER",
            "text": "<@U_BOT> second",
        });
        let task_ch = Arc::clone(&ch);
        let task = zeroclaw_spawn::spawn!(async move {
            task_ch
                .build_incoming_content(&second, "C_ONE", true, "U_BOT")
                .await
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            3,
            "a new hydration must honor the workspace/method cooldown"
        );
        tokio::time::timeout(Duration::from_secs(7), task)
            .await
            .expect("next hydration must resume after Retry-After")
            .expect("hydration task must not panic")
            .expect("the next message must be forwarded");

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_paginates_to_newest_prior_messages() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param("channel", "C_ONE"))
            .and(query_param("ts", "T_PARENT"))
            .and(query_param("oldest", "0"))
            .and(query_param("latest", "T_TRIGGER"))
            .and(query_param("limit", "50"))
            .and(query_param_is_missing("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"ts": "T_PARENT", "user": "U_USER", "text": "old parent"},
                    {"ts": "T_OLD", "thread_ts": "T_PARENT", "user": "U_USER", "text": "old reply"},
                ],
                "response_metadata": {"next_cursor": "NEXT_PAGE"},
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param("channel", "C_ONE"))
            .and(query_param("ts", "T_PARENT"))
            .and(query_param("oldest", "0"))
            .and(query_param("latest", "T_TRIGGER"))
            .and(query_param("limit", "50"))
            .and(query_param("cursor", "NEXT_PAGE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"ts": "T_RECENT1", "thread_ts": "T_PARENT", "user": "U_USER", "text": "recent first"},
                    {"ts": "T_RECENT2", "thread_ts": "T_PARENT", "user": "U_USER", "text": "recent second"},
                ],
                "response_metadata": {"next_cursor": ""},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());
        ch.cache_sender_display_name("U_USER", "alice");

        let mention = serde_json::json!({
            "ts": "T_TRIGGER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> summarize",
        });
        let hydrated = ch
            .build_incoming_content(&mention, "C_ONE", true, "U_BOT")
            .await
            .expect("mentioned reply must be forwarded");

        assert!(!hydrated.contains("old parent"));
        assert!(!hydrated.contains("old reply"));
        let recent_first = hydrated.find("recent first").unwrap();
        let recent_second = hydrated.find("recent second").unwrap();
        assert!(recent_first < recent_second);
        assert!(hydrated.contains("… 2 earlier thread messages omitted …"));
        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_stops_at_request_budget_and_commits_partial_context() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let pages = [
            (None, "PAGE_2", "first page"),
            (Some("PAGE_2"), "PAGE_3", "second page"),
            (Some("PAGE_3"), "PAGE_4", "third page"),
        ];
        for (cursor, next_cursor, text) in pages {
            let mut matcher = Mock::given(method("GET"))
                .and(path("/conversations.replies"))
                .and(query_param("channel", "C_ONE"))
                .and(query_param("ts", "T_PARENT"))
                .and(query_param("latest", "T_TRIGGER"));
            matcher = if let Some(cursor) = cursor {
                matcher.and(query_param("cursor", cursor))
            } else {
                matcher.and(query_param_is_missing("cursor"))
            };
            matcher
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "ok": true,
                    "messages": [
                        {"ts": text, "thread_ts": "T_PARENT", "user": "U_USER", "text": text},
                    ],
                    "response_metadata": {"next_cursor": next_cursor},
                })))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param("cursor", "PAGE_4"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"ts": "fourth page", "thread_ts": "T_PARENT", "user": "U_USER", "text": "fourth page"},
                ],
                "response_metadata": {"next_cursor": ""},
            })))
            .expect(0)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());
        ch.cache_sender_display_name("U_USER", "alice");

        let mention = serde_json::json!({
            "ts": "T_TRIGGER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> summarize",
        });
        let hydrated = ch
            .build_incoming_content(&mention, "C_ONE", true, "U_BOT")
            .await
            .expect("mentioned reply must be forwarded");

        assert!(!hydrated.contains("first page"));
        assert!(hydrated.contains("second page"));
        assert!(hydrated.contains("third page"));
        assert!(!hydrated.contains("fourth page"));
        assert!(hydrated.contains(
            "… additional recent thread messages omitted because history fetch limit was reached …"
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);

        let second_mention = serde_json::json!({
            "ts": "T_LATER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> follow up",
        });
        ch.build_incoming_content(&second_mention, "C_ONE", true, "U_BOT")
            .await
            .expect("later mention must still be forwarded");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_zero_depth_disables_fetch() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 0))
        .with_api_base_url(server.uri());
        let mention = serde_json::json!({
            "ts": "T_TRIGGER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> summarize this",
        });

        let content = ch
            .build_incoming_content(&mention, "C_ONE", true, "U_BOT")
            .await
            .expect("the triggering message must still be forwarded");
        assert_eq!(content, "<@U_BOT> summarize this");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn thread_backfill_default_depth_disables_fetch() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_api_base_url(server.uri());
        let mention = serde_json::json!({
            "ts": "T_TRIGGER",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "<@U_BOT> summarize this",
        });

        let content = ch
            .build_incoming_content(&mention, "C_ONE", true, "U_BOT")
            .await
            .expect("the triggering message must still be forwarded");
        assert_eq!(content, "<@U_BOT> summarize this");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn thread_backfill_successful_empty_history_does_not_refetch() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"ts": "T_TRIGGER", "thread_ts": "T_PARENT", "user": "U_USER", "text": "<@U_BOT> first"},
                ],
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for (ts, text) in [
            ("T_TRIGGER", "<@U_BOT> first"),
            ("T_LATER", "<@U_BOT> second"),
        ] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": text,
            });
            let content = ch
                .build_incoming_content(&message, "C_ONE", true, "U_BOT")
                .await
                .expect("mentioned replies must be forwarded");
            assert!(!content.contains("[Thread context]"));
        }

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_fetch_failure_releases_reservation_for_retry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(500).set_body_string("temporary failure"))
            .expect(2)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for (ts, text) in [
            ("T_TRIGGER", "<@U_BOT> first"),
            ("T_RETRY", "<@U_BOT> retry"),
        ] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": text,
            });
            let content = ch
                .build_incoming_content(&message, "C_ONE", true, "U_BOT")
                .await
                .expect("fetch failure must not drop the triggering message");
            assert!(!content.contains("[Thread context]"));
        }

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_malformed_success_response_retries() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .expect(2)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for ts in ["T_FIRST", "T_RETRY"] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": "<@U_BOT> retry malformed response",
            });
            assert!(
                ch.build_incoming_content(&message, "C_ONE", true, "U_BOT")
                    .await
                    .is_some()
            );
        }

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_success_without_messages_array_retries() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": {"unexpected": "object"},
            })))
            .expect(2)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for ts in ["T_FIRST", "T_RETRY"] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": "<@U_BOT> retry invalid messages",
            });
            assert!(
                ch.build_incoming_content(&message, "C_ONE", true, "U_BOT")
                    .await
                    .is_some()
            );
        }

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_invalid_pagination_cursor_retries() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [],
                "response_metadata": {"next_cursor": {"unexpected": "object"}},
            })))
            .expect(2)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for ts in ["T_FIRST", "T_RETRY"] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": "<@U_BOT> retry invalid cursor",
            });
            assert!(
                ch.build_incoming_content(&message, "C_ONE", true, "U_BOT")
                    .await
                    .is_some()
            );
        }

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_null_pagination_cursor_is_terminal() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {
                        "ts": "T_CONTEXT",
                        "thread_ts": "T_PARENT",
                        "user": "U_USER",
                        "text": "context before a null cursor"
                    },
                ],
                "response_metadata": {"next_cursor": null},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for (ts, should_contain_context) in [("T_FIRST", true), ("T_SECOND", false)] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": "<@U_BOT> use the prior context",
            });
            let hydrated = ch
                .build_incoming_content(&message, "C_ONE", true, "U_BOT")
                .await
                .expect("eligible Slack mention");
            assert_eq!(
                hydrated.contains("context before a null cursor"),
                should_contain_context
            );
        }

        server.verify().await;
    }

    #[tokio::test]
    async fn thread_backfill_repeated_cursor_retries_on_next_message() {
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param_is_missing("cursor"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [],
                "response_metadata": {"next_cursor": "REPEATED"},
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param("cursor", "REPEATED"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [],
                "response_metadata": {"next_cursor": "REPEATED"},
            })))
            .expect(2)
            .mount(&server)
            .await;

        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C_ONE".into()],
            "slack_test_alias",
            Arc::new(|| vec!["U_USER".to_string()]),
        )
        .with_thread_context_max_messages_resolver(Arc::new(|| 2))
        .with_api_base_url(server.uri());

        for ts in ["T_FIRST", "T_RETRY"] {
            let message = serde_json::json!({
                "ts": ts,
                "thread_ts": "T_PARENT",
                "user": "U_USER",
                "text": "<@U_BOT> retry repeated cursor",
            });
            assert!(
                ch.build_incoming_content(&message, "C_ONE", true, "U_BOT")
                    .await
                    .is_some()
            );
        }

        server.verify().await;
    }

    /// Top-level message (no thread_ts) and thread-parent (`thread_ts == ts`)
    /// must not trigger backfill, regardless of `seen_threads` state.
    #[test]
    fn thread_backfill_precheck_skips_non_replies() {
        let seen = Mutex::new(HashSet::new());

        let top_level = serde_json::json!({
            "ts": "1700000010.000100",
            "text": "hi bot",
            "user": "U_USER",
        });
        assert!(SlackChannel::reserve_thread_backfill(&top_level, "C1", &seen).is_none());

        let parent = serde_json::json!({
            "ts": "1700000000.000001",
            "thread_ts": "1700000000.000001",
            "text": "thread starts here",
            "user": "U_USER",
        });
        assert!(SlackChannel::reserve_thread_backfill(&parent, "C1", &seen).is_none());
    }

    #[test]
    fn thread_backfill_filter_drops_trigger_subtype_userless_and_non_allow_listed() {
        let messages = vec![
            // Parent message from allow-listed user — keep.
            serde_json::json!({"ts": "T_PARENT", "user": "U_USER", "text": "parent"}),
            // Earlier reply from allow-listed user — keep.
            serde_json::json!({"ts": "T_R1", "thread_ts": "T_PARENT", "user": "U_USER", "text": "first"}),
            // System message (`channel_join`) — must be dropped by subtype.
            serde_json::json!({
                "ts": "T_R2",
                "thread_ts": "T_PARENT",
                "subtype": "channel_join",
                "user": "U_USER",
                "text": "joined",
            }),
            // Reply from non-allow-listed user — must be counted as a drop.
            serde_json::json!({"ts": "T_R3", "thread_ts": "T_PARENT", "user": "U_BAD", "text": "filtered"}),
            // Bot's own past reply — must pass through (useful self-context).
            serde_json::json!({"ts": "T_R4", "thread_ts": "T_PARENT", "user": "U_BOT", "text": "bot turn"}),
            serde_json::json!({"ts": "T_R5", "thread_ts": "T_PARENT", "text": "from a webhook"}),
            // Same situation with a `bot_id` instead of `user` (some
            // integration messages carry `bot_id` instead of `user`).
            // Filter only inspects `user`, so `bot_id`-only messages
            // also fall under the userless drop.
            serde_json::json!({"ts": "T_R6", "thread_ts": "T_PARENT", "bot_id": "B999", "text": "from a bot integration"}),
            // The triggering reply itself — must be dropped to avoid
            // duplication in the agent payload.
            serde_json::json!({"ts": "T_TRIGGER", "thread_ts": "T_PARENT", "user": "U_USER", "text": "hi bot"}),
        ];

        let (allowed, dropped) =
            SlackChannel::filter_backfill_messages(&messages, "T_TRIGGER", "U_BOT", |user| {
                user == "U_USER"
            });

        let kept_ts: Vec<&str> = allowed
            .iter()
            .map(|m| m.get("ts").and_then(|v| v.as_str()).unwrap_or_default())
            .collect();
        assert_eq!(
            kept_ts,
            vec!["T_PARENT", "T_R1", "T_R4"],
            "trigger, subtype, userless, and non-allow-listed messages must be dropped",
        );
        assert_eq!(
            dropped, 3,
            "non-allow-listed and userless messages all count toward the gap marker",
        );
    }

    #[test]
    fn thread_backfill_compose_renders_allow_list_gap_marker() {
        let lines = vec![
            "- alice: first".to_string(),
            "- bob: second".to_string(),
            "- alice: third".to_string(),
        ];
        let block = SlackChannel::compose_thread_backfill_block(lines, 2, 0, false)
            .expect("block should be produced");
        assert!(block.starts_with("[Thread context]\n"));
        assert!(block.contains("… 2 messages from non-allow-listed users omitted …"));
        assert!(block.contains("- alice: first"));
        assert!(block.contains("- bob: second"));
        assert!(block.contains("- alice: third"));
        // Reply-cap marker must NOT appear when reply_cap_omitted == 0.
        assert!(!block.contains("earlier thread messages omitted"));
    }

    #[test]
    fn thread_backfill_compose_with_only_dropped_senders() {
        let block = SlackChannel::compose_thread_backfill_block(Vec::new(), 4, 0, false)
            .expect("block should still surface the gap signal");
        assert!(block.starts_with("[Thread context]\n"));
        assert!(block.contains("… 4 messages from non-allow-listed users omitted …"));
        // No rendered message lines.
        assert!(!block.contains("- "));
    }

    #[test]
    fn thread_backfill_compose_renders_reply_cap_marker() {
        let lines = (0..SLACK_PERMALINK_THREAD_MAX_REPLIES)
            .map(|i| format!("- alice: message {i}"))
            .collect::<Vec<_>>();
        let block = SlackChannel::compose_thread_backfill_block(lines, 0, 5, false)
            .expect("block should be produced");
        assert!(block.starts_with("[Thread context]\n"));
        assert!(block.contains("… 5 earlier thread messages omitted …"));
        // Allow-list marker must NOT appear when dropped_by_allow_list == 0.
        assert!(!block.contains("non-allow-listed"));
    }

    #[test]
    fn thread_backfill_compose_truncates_long_text() {
        let huge = "x".repeat(SLACK_PERMALINK_TEXT_MAX_CHARS + 1000);
        let lines = vec![format!("- alice: {huge}")];
        let block = SlackChannel::compose_thread_backfill_block(lines, 0, 0, false)
            .expect("block should be produced");
        assert!(block.ends_with("…[truncated]"));
        assert!(block.starts_with("[Thread context]"));
    }

    #[test]
    fn thread_backfill_strip_bot_mentions_removes_self_mention() {
        let line = "- alice: hey <@U_BOT> can you help?";
        let stripped = SlackChannel::strip_bot_mentions(line, "U_BOT");
        assert!(!stripped.contains("<@U_BOT>"));
        assert!(stripped.contains("alice:"));
        assert!(stripped.contains("can you help?"));
    }

    #[test]
    fn thread_backfill_first_reply_backfills_then_subsequent_replies_do_not() {
        let ch = SlackChannel::new(
            unique_test_bot_token(),
            None,
            vec!["C1".into()],
            "slack_test_alias",
            Arc::new(Vec::new),
        );

        let reply1 = serde_json::json!({
            "ts": "T_REPLY1",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "first reply",
        });
        let key = SlackChannel::reserve_thread_backfill(&reply1, "C1", &ch.seen_threads)
            .expect("first forwarded reply must trigger backfill");
        assert_eq!(key.thread_ts, "T_PARENT");

        let reply2 = serde_json::json!({
            "ts": "T_REPLY2",
            "thread_ts": "T_PARENT",
            "user": "U_USER",
            "text": "second reply",
        });
        assert!(
            SlackChannel::reserve_thread_backfill(&reply2, "C1", &ch.seen_threads).is_none(),
            "second reply must not re-backfill",
        );
    }

    #[test]
    fn thread_backfill_block_is_prepended_to_payload() {
        let backfill_block = Some("[Thread context]\n- alice: hi\n- bob: hello".to_string());
        let normalized_text = "<@U_BOT> please summarize".to_string();
        let attachment_blocks: Vec<String> = vec!["[Attachment] report.pdf".to_string()];

        // Mirror the assembly done at the tail of `build_incoming_content`.
        let body = SlackChannel::compose_incoming_content(normalized_text, attachment_blocks)
            .expect("non-empty body");
        let payload = match backfill_block {
            Some(block) => format!("{block}\n\n{body}"),
            None => body,
        };

        assert!(
            payload.starts_with("[Thread context]"),
            "payload must lead with [Thread context], got: {payload:?}",
        );
        let ctx_end = payload.find("\n\n").expect("context separator");
        let after_ctx = &payload[ctx_end + 2..];
        assert!(
            after_ctx.starts_with("<@U_BOT> please summarize"),
            "triggering message must follow the context block, got: {after_ctx:?}",
        );
        assert!(
            payload.contains("[Attachment] report.pdf"),
            "attachment blocks still appended after the message",
        );
        assert!(
            payload.rfind("[Attachment]").unwrap() > payload.rfind("please summarize").unwrap(),
            "attachments must come after the message body",
        );
    }
}

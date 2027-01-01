//! Unified memory-context injection: ONE policy and ONE renderer for the
//! memory preamble, applied at the turn engine.
//!
//! Replaces the per-path inline renderers (the three `loop_` sites, the
//! channel orchestrator's budgeted renderer, the agent-direct loader, and
//! the cron/daemon pre-prompt blocks). The injection decision is keyed on
//! [`TurnOrigin`] (who initiated the turn), resolved by
//! [`resolve_inject_policy`]; the pipeline in [`render_memory_context`] is
//! the uniform superset of the legacy renderers' behavior. Divergences from
//! any individual legacy path are deliberate and documented on the PR that
//! wires this module (uniform rigour: a per-path difference is an error
//! unless documented).
//!
//! Pipeline: recall (per session, key-deduped) -> time decay OR the gated
//! rerank stage (`rerank_enabled`: over-fetched candidate pool, then
//! recency/importance blend + duplicate collapse + optional MMR + trim,
//! replacing decay on that arm) -> relevance filter -> skip set (autosave
//! keys/content, `*_history` keys, image/video markers, `<tool_result`
//! blocks, optional Conversation-category exclusion) -> budget caps (entry
//! count, per-entry chars, total chars) -> `[Memory context]` wrapper.
//! Exactly one `MemoryRecall` observer event is emitted per render,
//! covering all recalls.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::time::Instant;

use zeroclaw_api::ingress::TurnOrigin;
use zeroclaw_memory::{
    self, MEMORY_CONTEXT_CLOSE, MEMORY_CONTEXT_OPEN, Memory, MemoryCategory, MemoryEntry, decay,
    inject_record::InjectionRecord, rerank,
};

use super::loop_::make_query_summary;
use crate::agent::TurnMeta;
use crate::observability::{Observer, ObserverEvent};
use crate::util::truncate_with_ellipsis;

/// Default recall limit per session: the runtime default `memory_recall_limit`.
pub const DEFAULT_RECALL_LIMIT: usize = zeroclaw_config::runtime_defaults::MEMORY_RECALL_LIMIT;
/// Default cap on rendered entries (from the channel renderer's budget).
pub const DEFAULT_MAX_ENTRIES: usize = 4;
/// Default per-entry character cap before ellipsis truncation.
pub const DEFAULT_ENTRY_MAX_CHARS: usize = 800;
/// Default total character budget for the rendered block.
pub const DEFAULT_MAX_TOTAL_CHARS: usize = 4_000;

/// The stable, per-agent-config half of the injection policy. Callers build
/// it from the agent's resolved memory config; the per-turn half (origin,
/// session scope, spawn-site suppression) arrives via
/// [`resolve_inject_policy`]'s arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryInjectConfig {
    /// Entries requested from each `recall` call.
    pub limit: usize,
    /// Entries scoring below this (post-decay) are dropped; entries without
    /// a score (non-vector backends) are kept. Callers supply the agent's
    /// configured `memory.min_relevance_score`.
    pub min_relevance_score: f64,
    /// Cap on rendered entries.
    pub max_entries: usize,
    /// Per-entry character cap (ellipsis-truncated beyond it).
    pub entry_max_chars: usize,
    /// Total character budget for the block.
    pub max_total_chars: usize,
    /// Gate for the rerank stage. Off (the default) keeps the pipeline on
    /// the time-decay arm, byte-identical to the pre-rerank renderer.
    pub rerank_enabled: bool,
    /// Candidate pool multiplier over `limit` when reranking: the stage
    /// over-fetches so blend/dedup/MMR have a pool to trim back down.
    pub candidate_multiplier: usize,
    /// Rerank stage parameters (strategy, threshold, blend weights, floor,
    /// final trim). Only consulted when `rerank_enabled` is set.
    pub rerank: rerank::RerankConfig,
    /// Prefix each entry with its storage date (`[from YYYY-MM-DD]`).
    pub date_stamp: bool,
    /// Rerank endpoint for the external strategy. Set only when the stage is
    /// on, the strategy is `external` and an endpoint is configured; without
    /// it the external strategy behaves as `none`.
    pub external_rerank: Option<zeroclaw_memory::ExternalRerankSettings>,
    /// Inject only entries first stored fewer than this many days before the
    /// turn. `None` injects entries of any age.
    pub max_age_days: Option<u32>,
}

impl Default for MemoryInjectConfig {
    fn default() -> Self {
        Self {
            limit: DEFAULT_RECALL_LIMIT,
            min_relevance_score: 0.0,
            max_entries: DEFAULT_MAX_ENTRIES,
            entry_max_chars: DEFAULT_ENTRY_MAX_CHARS,
            max_total_chars: DEFAULT_MAX_TOTAL_CHARS,
            rerank_enabled: false,
            candidate_multiplier: 1,
            rerank: rerank::RerankConfig::disabled(DEFAULT_RECALL_LIMIT, 0.0),
            date_stamp: true,
            external_rerank: None,
            max_age_days: None,
        }
    }
}

impl MemoryInjectConfig {
    /// Build the injection config from the agent's resolved memory config
    /// plus the effective recall limit. Threads the relevance floor and the
    /// rerank stage settings; budgets stay at the renderer defaults.
    ///
    /// The limit is clamped to `rerank::MAX_CANDIDATE_POOL` with or without
    /// reranking, so an unlimited setting (`usize::MAX`) or a configured value
    /// above the ceiling never reaches a memory backend as an unbounded or
    /// overflowing query limit.
    ///
    /// `nat64_prefixes` is the deployment's `security.nat64_prefixes`: the
    /// external rerank endpoint is checked through the same translations as
    /// every other egress path.
    #[must_use]
    pub fn from_memory_config(
        memory: &zeroclaw_config::schema::MemoryConfig,
        limit: usize,
        nat64_prefixes: &[String],
    ) -> Self {
        let limit = rerank::bounded_final_limit(limit);
        let rerank = build_rerank_config(memory, limit);
        let external_rerank = (memory.rerank_enabled
            && rerank.strategy == rerank::RerankStrategy::External)
            .then(|| external_rerank_settings(&memory.external_rerank, nat64_prefixes))
            .flatten();
        Self {
            limit,
            min_relevance_score: memory.min_relevance_score,
            rerank_enabled: memory.rerank_enabled,
            candidate_multiplier: memory.candidate_multiplier.max(1),
            rerank,
            date_stamp: memory.recall_date_stamp,
            external_rerank,
            max_age_days: memory.inject_max_age_days,
            ..Default::default()
        }
    }
}

fn external_rerank_settings(
    external: &zeroclaw_config::schema::MemoryExternalRerankConfig,
    nat64_prefixes: &[String],
) -> Option<zeroclaw_memory::ExternalRerankSettings> {
    let endpoint = external.endpoint.trim();
    if endpoint.is_empty() {
        return None;
    }
    Some(zeroclaw_memory::ExternalRerankSettings {
        endpoint: endpoint.to_string(),
        model: external.model.trim().to_string(),
        timeout: std::time::Duration::from_millis(external.timeout_ms.max(1)),
        max_candidates: external.max_candidates.max(1),
        allow_private_endpoint: external.allow_private_endpoint,
        nat64_prefixes: zeroclaw_memory::ExternalRerankSettings::parse_nat64_prefixes(
            nat64_prefixes,
        ),
        min_score: external.min_score,
        api_key: external
            .api_key
            .as_deref()
            .and_then(zeroclaw_memory::RerankApiKey::new),
        tls_ca_cert_path: external
            .tls_ca_cert_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from),
    })
}

/// Materialize the rerank stage config from the canonical memory config.
/// An unknown `rerank_strategy` falls back to no advanced rerank (the blend,
/// duplicate collapse, and trim still run) with a once-per-process warning.
fn build_rerank_config(
    memory: &zeroclaw_config::schema::MemoryConfig,
    final_limit: usize,
) -> rerank::RerankConfig {
    let strategy = match memory.rerank_strategy.trim().to_ascii_lowercase().as_str() {
        "mmr" => rerank::RerankStrategy::Mmr {
            lambda: memory.mmr_lambda,
        },
        "external" => rerank::RerankStrategy::External,
        "none" | "" => rerank::RerankStrategy::None,
        other => {
            static WARN_ONCE: std::sync::Once = std::sync::Once::new();
            WARN_ONCE.call_once(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "rerank_strategy": other,
                        })),
                    "unknown memory rerank_strategy; falling back to no advanced rerank"
                );
            });
            rerank::RerankStrategy::None
        }
    };

    // Cap the candidate pool at the requested over-fetch (limit * multiplier),
    // bounded so a mis-sized config or an over-returning backend cannot feed an
    // unbounded pool into the rerank scans. `candidate_multiplier` is validated
    // to `1..=MAX_MEMORY_RERANK_CANDIDATE_MULTIPLIER` at config load.
    let final_limit = rerank::bounded_final_limit(final_limit);
    let candidate_pool_cap = final_limit
        .max(1)
        .saturating_mul(memory.candidate_multiplier.max(1));

    rerank::RerankConfig {
        strategy,
        threshold: memory.rerank_threshold,
        importance_weight: memory.importance_weight,
        recency_weight: memory.recency_weight,
        min_relevance_score: memory.min_relevance_score,
        final_limit,
        candidate_pool_cap: rerank::bounded_pool_cap(final_limit, candidate_pool_cap),
    }
}

/// The per-turn memory half carried on `ToolLoop`: the handle plus the
/// recall inputs only the entry point knows. Entry points that own a memory
/// pass `Some`; nested sub-turn sites pass `None`.
pub struct TurnMemory<'a> {
    /// The agent's memory backend for this turn.
    pub handle: &'a dyn Memory,
    /// The RAW user message to recall against (before any timestamp or
    /// site-added prefix reaches the history message).
    pub query: String,
    /// Session scopes to recall from (multi-scope recalls are key-deduped
    /// in order). Empty means one unscoped recall.
    pub sessions: Vec<Option<String>>,
    /// Spawn-site opt-out (e.g. a cron job with `uses_memory = false`).
    pub suppress: bool,
    /// The stable config half (limits, relevance floor, budgets).
    pub cfg: MemoryInjectConfig,
}

/// The resolved injection decision for one turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectPolicy {
    /// No injection: nested sub-turns, or a spawn site suppressed it.
    Skip,
    /// Inject via the uniform pipeline.
    Inject {
        /// Drop `MemoryCategory::Conversation` entries. True for scheduled
        /// origins (chat history must not leak into autonomous runs,
        /// and for turns without a session scope (without a session filter,
        /// other channels' conversations would bleed in).
        exclude_conversation: bool,
    },
}

#[must_use]
pub fn resolve_inject_policy(
    origin: TurnOrigin,
    has_session: bool,
    suppress: bool,
) -> InjectPolicy {
    if suppress {
        return InjectPolicy::Skip;
    }
    match origin {
        TurnOrigin::SubTurn => InjectPolicy::Skip,
        TurnOrigin::Cron | TurnOrigin::Daemon => InjectPolicy::Inject {
            exclude_conversation: true,
        },
        TurnOrigin::Interactive | TurnOrigin::Channel | TurnOrigin::AgentDirect => {
            InjectPolicy::Inject {
                exclude_conversation: !has_session,
            }
        }
    }
}

/// The uniform skip set: entries no path wants in a preamble. Union of the
/// legacy renderers' filters (the channel renderer's set was the widest).
fn should_skip_entry(key: &str, content: &str) -> bool {
    if zeroclaw_memory::is_assistant_autosave_key(key) {
        return true;
    }
    // Raw per-turn user messages: re-injecting them makes each recalled
    // entry embed all prior generations, growing exponentially. Consolidated
    // knowledge is already promoted to Core/Daily entries.
    if zeroclaw_memory::is_user_autosave_key(key) {
        return true;
    }
    if zeroclaw_memory::should_skip_autosave_content(content) {
        return true;
    }
    // Channel history blobs are session transcripts, not knowledge.
    if key.trim().to_ascii_lowercase().ends_with("_history") {
        return true;
    }
    // The renderer inserts ": " after the key, which can complete a marker
    // prefix even when neither stored field contains the colon.
    if key.ends_with("[IMAGE") || key.ends_with("[VIDEO") {
        return true;
    }
    if [key, content]
        .iter()
        .any(|field| field.contains("[IMAGE:") || field.contains("[VIDEO:"))
    {
        return true;
    }
    // Orphan tool_result blocks recalled into a fresh session present the
    // model with a result that has no preceding call.
    if content.contains("<tool_result") {
        return true;
    }
    false
}

/// Whether the renderer can inject `entry`: the same checks it applies
/// while building the block, so recall can tell how many returned rows it
/// will drop.
fn is_injectable(entry: &MemoryEntry, exclude_conversation: bool) -> bool {
    if exclude_conversation && matches!(entry.category, MemoryCategory::Conversation) {
        return false;
    }
    !should_skip_entry(&entry.key, &entry.content)
}

/// Extra recalls per scope, without reranking, when rows the renderer drops
/// (for example the turn's own autosaved input) take recall slots.
const MAX_REFILL_ROUNDS: usize = 2;

/// The `YYYY-MM-DD` prefix of an RFC3339 timestamp, or `None` when the value
/// is not shaped like one. A prefix check, not a full parse: a backend that
/// stores something else renders the untagged line rather than a half-parsed
/// date.
fn stored_on(timestamp: &str) -> Option<&str> {
    let date = timestamp.get(..10)?;
    let ok = date.as_bytes().iter().enumerate().all(|(i, b)| match i {
        4 | 7 => *b == b'-',
        _ => b.is_ascii_digit(),
    });
    ok.then_some(date)
}

/// Maximum characters of the normalized user message kept as the automatic
/// memory recall query. A giant attachment preview must never become the raw
/// FTS5 retrieval query; the memory crate also caps/dedupes terms defensively.
const MAX_MEMORY_RECALL_QUERY_CHARS: usize = 512;

/// Inline attachment markers stripped before a message becomes an automatic
/// memory recall query.
///
/// Mirrors `zeroclaw-channels::util::ATTACHMENT_KINDS` (not importable from
/// `zeroclaw-kernel` per microkernel dependency direction), plus `ATTACHMENT`
/// for Lark/Slack fallback markers.
static ATTACHMENT_MARKER_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)\[\s*(?:IMAGE|PHOTO|DOCUMENT|FILE|VIDEO|AUDIO|VOICE|LOCATION|ATTACHMENT)\s*:[^\]]*\]",
    )
    .expect("attachment marker regex must compile")
});

/// `[Document: name]` marker header; paired with `strip_document_markers` to
/// also remove an immediately following saved path (including filenames with
/// spaces) without stripping same-line user prose.
static DOCUMENT_MARKER_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\[\s*DOCUMENT\s*:([^\]]*)\]")
        .expect("document marker regex must compile")
});

static DOCUMENT_PATH_PREFIX_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:/|~/|\.\.?[\\/]|[A-Za-z]:[\\/]|\\\\|[a-zA-Z][a-zA-Z0-9+.-]*://)")
            .expect("document path prefix regex must compile")
    });

/// Build the automatic memory recall query from a raw turn message: drop
/// inline attachment markers and file preview blocks, collapse whitespace, and
/// cap the normalized output at `MAX_MEMORY_RECALL_QUERY_CHARS`.
fn memory_recall_query(raw: &str) -> String {
    let without_preview = strip_file_previews(raw);
    let without_documents = strip_document_markers(&without_preview);
    let without_markers = ATTACHMENT_MARKER_RE.replace_all(&without_documents, " ");
    let mut query = String::with_capacity(MAX_MEMORY_RECALL_QUERY_CHARS);
    let mut chars = 0usize;
    for token in without_markers.split_whitespace() {
        if !query.is_empty() {
            if chars + 1 >= MAX_MEMORY_RECALL_QUERY_CHARS {
                break;
            }
            query.push(' ');
            chars += 1;
        } else if chars >= MAX_MEMORY_RECALL_QUERY_CHARS {
            break;
        }
        for ch in token.chars() {
            if chars >= MAX_MEMORY_RECALL_QUERY_CHARS {
                break;
            }
            query.push(ch);
            chars += 1;
        }
    }
    query
}

/// Strip `[Document: name]` markers and any immediately following saved path on
/// the same line (including paths whose filename contains spaces), while
/// preserving trailing user prose.
fn strip_document_markers(raw: &str) -> Cow<'_, str> {
    let Some(first) = DOCUMENT_MARKER_RE.captures(raw) else {
        return Cow::Borrowed(raw);
    };
    let mut out = String::with_capacity(raw.len().min(MAX_MEMORY_RECALL_QUERY_CHARS * 2));
    let mut cursor = 0usize;
    let mut next_caps = Some(first);
    while let Some(caps) = next_caps {
        let Some(whole) = caps.get(0) else {
            break;
        };
        out.push_str(raw.get(cursor..whole.start()).unwrap_or_default());
        out.push(' ');
        let name = caps.get(1).map_or("", |m| m.as_str()).trim();
        let after_marker = whole.end();
        cursor = after_marker
            + document_path_tail_len(raw.get(after_marker..).unwrap_or_default(), name);
        next_caps = DOCUMENT_MARKER_RE.captures_at(raw, cursor);
    }
    out.push_str(raw.get(cursor..).unwrap_or_default());
    Cow::Owned(out)
}

/// Maximum bytes scanned past a `[Document: name]` marker when looking for a
/// same-line saved path (including filenames with spaces). Keeps per-marker
/// work strictly O(1) on long single-line inputs.
const MAX_DOCUMENT_PATH_SCAN_BYTES: usize = 1024;

/// Return the byte length of an optional same-line saved path immediately
/// following a `[Document: name]` marker (including leading horizontal spaces).
fn document_path_tail_len(rest: &str, doc_name: &str) -> usize {
    let ws_len = rest
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    if ws_len == 0 {
        return 0;
    }
    let after_ws = rest.get(ws_len..).unwrap_or_default();
    let mut scan_limit = after_ws.len().min(MAX_DOCUMENT_PATH_SCAN_BYTES);
    while scan_limit > 0 && !after_ws.is_char_boundary(scan_limit) {
        scan_limit -= 1;
    }
    let window = after_ws.get(..scan_limit).unwrap_or_default();
    if !DOCUMENT_PATH_PREFIX_RE.is_match(window) {
        return 0;
    }
    let line_len = window.find('\n').unwrap_or(window.len());
    let line = window
        .get(..line_len)
        .unwrap_or_default()
        .trim_end_matches('\r');

    // Prefer matching up to the declared filename so paths containing spaces
    // (e.g. `/tmp/telegram_files/annual report.pdf`) are stripped completely
    // without eating a trailing same-line user question.
    if !doc_name.is_empty() {
        let mut search_from = 0usize;
        while let Some(rel) = line.get(search_from..).and_then(|s| s.find(doc_name)) {
            let start = search_from + rel;
            let end = start + doc_name.len();
            let prefix = line.get(..start).unwrap_or_default();
            let valid_before = prefix
                .bytes()
                .last()
                .is_some_and(|b| matches!(b, b'/' | b'\\' | b'_' | b'-'));
            let valid_after = line
                .get(end..)
                .and_then(|s| s.bytes().next())
                .is_none_or(|b| b.is_ascii_whitespace());
            if valid_before && valid_after && !prefix.contains(" /") && !prefix.contains(" \\") {
                return ws_len + end;
            }
            search_from = start + 1;
            while search_from < line.len() && !line.is_char_boundary(search_from) {
                search_from += 1;
            }
        }
    }

    // Fallback for content-addressed or renamed paths (e.g. sha256 hashes):
    // strip the single whitespace-delimited path token (advancing the outer
    // cursor past the entire token keeps total work linear).
    let token_len = after_ws
        .bytes()
        .take_while(|b| !b.is_ascii_whitespace())
        .count();
    ws_len + token_len
}

/// Remove each `[FILE:...]` fenced preview block while preserving text outside
/// the preview (for example a debounced follow-up question and its code block).
fn strip_file_previews(raw: &str) -> Cow<'_, str> {
    static FILE_PREVIEW_HEADER_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?i)\[\s*FILE\s*:[^\]]*\]\s*```[^\n]*\n")
                .expect("file preview header regex must compile")
        });

    let Some(first_header) = FILE_PREVIEW_HEADER_RE.find(raw) else {
        return Cow::Borrowed(raw);
    };
    let mut out = String::with_capacity(raw.len().min(MAX_MEMORY_RECALL_QUERY_CHARS * 2));
    let mut cursor = 0;
    let mut next_header = Some(first_header);
    while let Some(header) = next_header {
        // Offsets come from regex matches plus ASCII newline/fence scans, so
        // every range is a UTF-8 char boundary.
        out.push_str(raw.get(cursor..header.start()).unwrap_or_default());
        let body_start = header.end();
        let Some(body_end) = find_file_preview_body_end(raw, body_start) else {
            // A malformed preview has no unambiguous end. Drop the remaining
            // suffix so preview bytes never become recall text and no later
            // header rescans it.
            out.push(' ');
            return Cow::Owned(out);
        };
        out.push(' ');
        cursor = body_end;
        next_header = FILE_PREVIEW_HEADER_RE.find_at(raw, cursor);
    }
    out.push_str(raw.get(cursor..).unwrap_or_default());
    Cow::Owned(out)
}

/// Return the byte offset of the newline terminating a preview's closing fence
/// line (or `raw.len()`), or `None` if the header has no closing fence. Embedded
/// Markdown fences (backtick or tilde, tracking their opening run length) are
/// paired before treating a column-0 bare three-backtick line as the preview
/// close.
fn find_file_preview_body_end(raw: &str, body_start: usize) -> Option<usize> {
    let mut offset = body_start;
    let mut embedded_fence: Option<(u8, usize)> = None;
    while offset < raw.len() {
        let rest = raw.get(offset..)?;
        let line_end = rest.find('\n').map_or(raw.len(), |index| offset + index);
        let line = raw.get(offset..line_end)?;
        let line = line.trim_end_matches('\r');
        let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
        // CommonMark fenced code blocks allow at most 3 leading spaces; outer
        // preview closing fences are emitted at column 0.
        if leading_spaces <= 3 {
            let trimmed = line.get(leading_spaces..).unwrap_or_default();
            let fence_char = trimmed.bytes().next().filter(|b| *b == b'`' || *b == b'~');
            if let Some(ch) = fence_char {
                let fence_len = trimmed.bytes().take_while(|b| *b == ch).count();
                if fence_len >= 3 {
                    let info = trimmed.get(fence_len..).unwrap_or_default().trim();
                    if let Some((open_ch, open_len)) = embedded_fence {
                        if ch == open_ch && fence_len >= open_len && info.is_empty() {
                            embedded_fence = None;
                        }
                    } else if leading_spaces == 0 && ch == b'`' && fence_len == 3 && info.is_empty()
                    {
                        return Some(line_end);
                    } else if ch == b'~' || !info.contains('`') {
                        // CommonMark forbids backticks in a backtick fence info
                        // string, so inline code spans like ```code``` are not
                        // fence openers.
                        embedded_fence = Some((ch, fence_len));
                    }
                }
            }
        }
        if line_end == raw.len() {
            break;
        }
        offset = line_end + 1;
    }
    None
}

pub async fn render_memory_context(
    mem: &dyn Memory,
    observer: &dyn Observer,
    user_msg: &str,
    sessions: &[Option<&str>],
    cfg: &MemoryInjectConfig,
    exclude_conversation: bool,
    turn: TurnMeta<'_>,
) -> String {
    let backend = mem.name().to_string();

    // Over-fetch a larger candidate pool only when reranking is enabled;
    // otherwise recall exactly `limit` prompt candidates, not archive rows.
    let recall_limit = if cfg.rerank_enabled {
        let requested_pool = cfg
            .limit
            .saturating_mul(cfg.candidate_multiplier)
            .max(cfg.limit)
            .max(cfg.rerank.candidate_pool_cap);
        rerank::bounded_pool_cap(cfg.limit.max(cfg.rerank.final_limit), requested_pool)
    } else {
        cfg.limit
    };

    let recall_query = if backend == "none" || recall_limit == 0 {
        String::new()
    } else {
        memory_recall_query(user_msg)
    };
    let skip_recall = recall_query.is_empty();
    let query_summary = make_query_summary(&recall_query);

    let start = Instant::now();
    let mut entries: Vec<MemoryEntry> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut any_ok = skip_recall;
    // A turn with no session scopes still recalls once, unscoped.
    let scopes: &[Option<&str>] = if sessions.is_empty() {
        &[None]
    } else {
        sessions
    };
    for session_id in scopes.iter().filter(|_| !skip_recall) {
        // Without reranking, recall asks for exactly `recall_limit` rows. Rows
        // the renderer drops (the turn's own autosaved input, assistant
        // autosaves, history blobs) would then take slots that a stored
        // memory should fill, and with a limit of 1 the block comes out
        // empty. When a full page held such rows, ask again for that many
        // more, then keep `recall_limit` injectable rows. A page with no
        // dropped rows leaves the request unchanged. The rerank arm already
        // over-fetches and filters before its trim.
        // `page` holds the latest successful page and the limit it was
        // fetched with, so a refill that fails still injects what the
        // previous page found.
        let mut want = recall_limit;
        let mut page = None;
        for round in 0..=MAX_REFILL_ROUNDS {
            match mem
                .recall_for_prompt(&recall_query, want, *session_id)
                .await
            {
                Ok(recalled) => {
                    any_ok = true;
                    let dropped = recalled
                        .iter()
                        .filter(|entry| !is_injectable(entry, exclude_conversation))
                        .count();
                    let next = recall_limit.saturating_add(dropped);
                    let refill = !cfg.rerank_enabled
                        && recall_limit > 0
                        && dropped > 0
                        && recalled.len() >= want
                        && next > want
                        && round < MAX_REFILL_ROUNDS;
                    page = Some((recalled, want));
                    if refill {
                        want = next;
                        continue;
                    }
                }
                Err(_) => {
                    // Swallowed: memory failure must not fail the turn.
                }
            }
            break;
        }
        let Some((recalled, fetched_with)) = page else {
            continue;
        };
        let refilled = fetched_with > recall_limit;
        let mut kept = 0usize;
        for entry in recalled {
            if refilled {
                if !is_injectable(&entry, exclude_conversation) {
                    continue;
                }
                if kept >= recall_limit {
                    break;
                }
                kept += 1;
            }
            if seen_keys.insert(entry.key.clone()) {
                entries.push(entry);
            }
        }
    }
    let duration = start.elapsed();

    observer.record_event(&ObserverEvent::MemoryRecall {
        query_summary,
        duration,
        num_entries: entries.len(),
        backend,
        success: any_ok,
        channel: Some(turn.channel_name.to_string()),
        agent_alias: turn.agent_alias.map(str::to_string),
        turn_id: Some(turn.turn_id.to_string()),
    });

    let mut record = InjectionRecord::new(entries.len(), chrono::Utc::now());
    // Age gate, before the rerank so the endpoint scores only entries that
    // could be injected.
    if let Some(max_age_days) = cfg.max_age_days {
        record.dropped_too_old(zeroclaw_memory::inject_age::retain_stored_within(
            &mut entries,
            max_age_days,
            record.now(),
        ));
    }

    if skip_recall {
        // Attachment-only / empty normalized query: keep the observer and
        // injection-record contracts without calling the recent-entries path.
    } else if cfg.rerank_enabled {
        // Relevance plane: blend (retrieval + importance + recency), collapse
        // near-duplicates, optionally diversify via MMR, apply the floor, and
        // trim back to the recall limit. The blend's recency factor subsumes
        // time decay, so this arm replaces it; the budget loop below still
        // caps the rendered block. The eligibility predicate mirrors the
        // renderer's skip set so ineligible rows are dropped before the trim,
        // not after, letting over-fetched candidates fill the freed slots.
        let is_eligible = |entry: &MemoryEntry| is_injectable(entry, exclude_conversation);
        entries = match (&cfg.external_rerank, cfg.rerank.strategy) {
            (Some(external), rerank::RerankStrategy::External) => record.external_rerank(
                external
                    .rerank_pool(
                        entries,
                        &cfg.rerank,
                        is_eligible,
                        &recall_query,
                        turn.turn_id,
                    )
                    .await,
            ),
            _ => rerank::run(entries, &cfg.rerank, is_eligible),
        };
    } else {
        // Older non-Core memories score lower; Core is evergreen.
        decay::apply_time_decay(&mut entries, decay::DEFAULT_HALF_LIFE_DAYS);
    }

    let mut context = String::new();
    let mut included = 0usize;
    let mut used_chars = 0usize;

    for entry in entries.iter().filter(|e| match e.score {
        Some(score) => score >= cfg.min_relevance_score,
        None => true, // keep unscored entries (non-vector backends)
    }) {
        if included >= cfg.max_entries {
            break;
        }
        if !is_injectable(entry, exclude_conversation) {
            continue;
        }

        let content = if entry.content.chars().count() > cfg.entry_max_chars {
            truncate_with_ellipsis(&entry.content, cfg.entry_max_chars)
        } else {
            entry.content.clone()
        };

        let mut line = String::new();
        // Without the stamp a days-old sentence renders identically to the
        // live user turn it is prepended to — an observed cause of stale
        // values being copied into fresh tool calls.
        let stamp = cfg
            .date_stamp
            .then(|| stored_on(&entry.timestamp))
            .flatten();
        let _ = match stamp {
            Some(date) => writeln!(line, "- [from {date}] {}: {}", entry.key, content),
            None => writeln!(line, "- {}: {}", entry.key, content),
        };
        let line_chars = line.chars().count();
        if used_chars + line_chars > cfg.max_total_chars {
            break;
        }

        if included == 0 {
            context.push_str(MEMORY_CONTEXT_OPEN);
            context.push('\n');
        }
        context.push_str(&line);
        used_chars += line_chars;
        included += 1;
        record.injected(entry);
    }

    let session_keys: Vec<&str> = sessions.iter().flatten().copied().collect();
    record.emit(turn.turn_id, &session_keys);

    if included > 0 {
        context.push_str(MEMORY_CONTEXT_CLOSE);
        context.push_str("\n\n");
    }

    context
}

/// Strip a `render_memory_context` preamble off the front of `content`.
/// `preamble` is the exact block the injecting call recorded rendering
/// (`run_tool_call_loop`'s `injected_memory_preamble` out-param) — never a
/// generic marker pattern, since a genuine user message can legitimately
/// start with the same marker text. Matching the exact rendered string (the
/// specific recalled entries, not just the wrapper) is also what makes this
/// safe to call on a buffer the injection never touched at all: a
/// pre-injection clone of the message (the ordinary no-trim write-back path
/// keeps one, separate from the buffer the injector actually mutated) simply
/// won't start with that exact string, so `strip_prefix` is a no-op there.
/// `None`, or a preamble that isn't an exact prefix of `content`, is a
/// no-op: the preamble is provider-only per-turn context that must never be
/// persisted into durable/canonical history (trim write-back, session
/// storage), only sent to the provider for the turn that recalled it.
pub(crate) fn strip_memory_context_preamble<'a>(
    content: &'a str,
    preamble: Option<&str>,
) -> &'a str {
    preamble
        .and_then(|p| content.strip_prefix(p))
        .unwrap_or(content)
}

/// Strip a trailing `render_memory_context` suffix off the end of `content`.
/// Mirrors [`strip_memory_context_preamble`] for channel turns that place
/// volatile recalled memory after the stable user message so exact-prefix
/// caches match the persisted user turn before diverging.
pub(crate) fn strip_memory_context_suffix<'a>(content: &'a str, suffix: Option<&str>) -> &'a str {
    suffix
        .and_then(|s| content.strip_suffix(s))
        .unwrap_or(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::collections::HashMap;

    fn entry(
        key: &str,
        content: &str,
        category: MemoryCategory,
        score: Option<f64>,
    ) -> MemoryEntry {
        MemoryEntry {
            principal_id: None,
            id: key.to_string(),
            key: key.to_string(),
            content: content.to_string(),
            category,
            // A current timestamp keeps time decay a no-op in tests.
            timestamp: chrono::Utc::now().to_rfc3339(),
            session_id: None,
            score,
            namespace: "default".into(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: None,
            agent_id: None,
        }
    }

    /// Recall returns the fixture list for the requested session scope;
    /// `fail` simulates a backend error. `recalls` counts backend recalls
    /// for decorator-composition tests, while requested limits are recorded
    /// so rerank tests can assert the over-fetch gating. `honor_limit`
    /// returns only the first `limit` rows, as a ranked backend does.
    struct FixtureMemory {
        by_session: HashMap<Option<String>, Vec<MemoryEntry>>,
        fail: bool,
        /// Recalls from this 0-based call on fail; `usize::MAX` never does.
        fail_from_call: usize,
        honor_limit: bool,
        recalls: std::sync::atomic::AtomicUsize,
        recorded_limits: Mutex<Vec<usize>>,
        recorded_queries: Mutex<Vec<String>>,
    }

    impl FixtureMemory {
        fn with(entries: Vec<MemoryEntry>) -> Self {
            let mut by_session = HashMap::new();
            by_session.insert(None, entries);
            Self::with_sessions(by_session)
        }

        /// A ranked backend: recall returns the first `limit` rows.
        fn ranked(entries: Vec<MemoryEntry>) -> Self {
            Self {
                honor_limit: true,
                ..Self::with(entries)
            }
        }

        fn with_sessions(by_session: HashMap<Option<String>, Vec<MemoryEntry>>) -> Self {
            Self {
                by_session,
                fail: false,
                fail_from_call: usize::MAX,
                honor_limit: false,
                recalls: std::sync::atomic::AtomicUsize::new(0),
                recorded_limits: Mutex::new(Vec::new()),
                recorded_queries: Mutex::new(Vec::new()),
            }
        }

        fn failing() -> Self {
            Self {
                by_session: HashMap::new(),
                fail: true,
                fail_from_call: usize::MAX,
                honor_limit: false,
                recalls: std::sync::atomic::AtomicUsize::new(0),
                recorded_limits: Mutex::new(Vec::new()),
                recorded_queries: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Memory for FixtureMemory {
        async fn store(
            &self,
            _key: &str,
            _content: &str,
            _category: MemoryCategory,
            _session_id: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn recall(
            &self,
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            _since: Option<&str>,
            _until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            let call = self
                .recalls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.recorded_limits.lock().push(limit);
            self.recorded_queries.lock().push(query.to_string());
            if self.fail || call >= self.fail_from_call {
                anyhow::bail!("backend down");
            }
            let mut rows = self
                .by_session
                .get(&session_id.map(str::to_string))
                .cloned()
                .unwrap_or_default();
            if self.honor_limit {
                rows.truncate(limit);
            }
            Ok(rows)
        }

        async fn get(&self, _key: &str) -> anyhow::Result<Option<MemoryEntry>> {
            Ok(None)
        }

        async fn list(
            &self,
            _category: Option<&MemoryCategory>,
            _session_id: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            Ok(vec![])
        }

        async fn forget(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }

        async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> anyhow::Result<bool> {
            Ok(true)
        }

        async fn count(&self) -> anyhow::Result<usize> {
            Ok(0)
        }

        async fn health_check(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "fixture"
        }

        async fn store_with_agent(
            &self,
            _key: &str,
            _content: &str,
            _category: MemoryCategory,
            _session_id: Option<&str>,
            _namespace: Option<&str>,
            _importance: Option<f64>,
            _agent_id: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn recall_for_agents(
            &self,
            _allowed_agent_ids: &[&str],
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            self.recall(query, limit, session_id, since, until).await
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for FixtureMemory {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Memory(
                ::zeroclaw_api::attribution::MemoryKind::InMemory,
            )
        }
        fn alias(&self) -> &str {
            "FixtureMemory"
        }
    }

    /// Records MemoryRecall events: (num_entries, success).
    #[derive(Default)]
    struct RecordingObserver {
        recalls: Mutex<Vec<(usize, bool)>>,
        events: Mutex<Vec<ObserverEvent>>,
    }

    impl Observer for RecordingObserver {
        fn record_event(&self, event: &ObserverEvent) {
            self.events.lock().push(event.clone());
            if let ObserverEvent::MemoryRecall {
                num_entries,
                success,
                ..
            } = event
            {
                self.recalls.lock().push((*num_entries, *success));
            }
        }

        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}

        fn name(&self) -> &str {
            "recording"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    // ── policy ────────────────────────────────────────────────────────────

    #[test]
    fn policy_sub_turn_never_injects() {
        assert_eq!(
            resolve_inject_policy(TurnOrigin::SubTurn, true, false),
            InjectPolicy::Skip
        );
        assert_eq!(
            resolve_inject_policy(TurnOrigin::SubTurn, false, false),
            InjectPolicy::Skip
        );
    }

    #[test]
    fn policy_scheduled_origins_always_exclude_conversation() {
        for origin in [TurnOrigin::Cron, TurnOrigin::Daemon] {
            for has_session in [true, false] {
                assert_eq!(
                    resolve_inject_policy(origin, has_session, false),
                    InjectPolicy::Inject {
                        exclude_conversation: true
                    }
                );
            }
        }
    }

    #[test]
    fn policy_user_facing_origins_key_exclusion_on_session_scope() {
        for origin in [
            TurnOrigin::Interactive,
            TurnOrigin::Channel,
            TurnOrigin::AgentDirect,
        ] {
            assert_eq!(
                resolve_inject_policy(origin, true, false),
                InjectPolicy::Inject {
                    exclude_conversation: false
                }
            );
            assert_eq!(
                resolve_inject_policy(origin, false, false),
                InjectPolicy::Inject {
                    exclude_conversation: true
                }
            );
        }
    }

    #[test]
    fn policy_suppress_overrides_every_origin() {
        for origin in [
            TurnOrigin::Interactive,
            TurnOrigin::Channel,
            TurnOrigin::Cron,
            TurnOrigin::Daemon,
            TurnOrigin::AgentDirect,
            TurnOrigin::SubTurn,
        ] {
            assert_eq!(
                resolve_inject_policy(origin, true, true),
                InjectPolicy::Skip
            );
        }
    }

    // ── renderer ──────────────────────────────────────────────────────────

    #[test]
    fn stored_on_takes_the_date_from_an_rfc3339_timestamp() {
        assert_eq!(
            stored_on("2026-09-01T16:35:55.123456789-04:00"),
            Some("2026-09-01")
        );
        assert_eq!(stored_on("2026-09-01T00:00:00Z"), Some("2026-09-01"));
    }

    // A backend that stores something else renders the untagged line rather
    // than a half-parsed date.
    #[test]
    fn stored_on_rejects_anything_not_shaped_like_a_date() {
        assert_eq!(stored_on(""), None);
        assert_eq!(stored_on("2026-09-0"), None);
        assert_eq!(stored_on("yesterday!!"), None);
        assert_eq!(stored_on("2026/09/01T00:00:00Z"), None);
        assert_eq!(stored_on("20260901T00:00:00Z"), None);
    }

    // Multi-byte content must not panic the 10-byte prefix slice.
    #[test]
    fn stored_on_is_safe_on_a_non_ascii_timestamp() {
        assert_eq!(stored_on("20261日01T00:00:00Z"), None);
    }

    #[tokio::test]
    async fn an_entry_without_a_usable_timestamp_renders_untagged() {
        let mut e = entry(
            "user_preference",
            "prefers concise answers",
            MemoryCategory::Core,
            Some(0.9),
        );
        e.timestamp = "not-a-timestamp".into();
        let mem = FixtureMemory::with(vec![e]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "how should I answer",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(
            context.contains("- user_preference: prefers concise answers"),
            "unparseable timestamp must fall back to the untagged line, got: {context}"
        );
        assert!(!context.contains("[from"), "got: {context}");
    }

    #[tokio::test]
    async fn the_date_stamp_gate_off_renders_untagged() {
        let mem = FixtureMemory::with(vec![entry(
            "user_preference",
            "prefers concise answers",
            MemoryCategory::Core,
            Some(0.9),
        )]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "how should I answer",
            &[],
            &MemoryInjectConfig {
                date_stamp: false,
                ..Default::default()
            },
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(
            context.contains("- user_preference: prefers concise answers"),
            "got: {context}"
        );
        assert!(!context.contains("[from"), "got: {context}");
    }

    #[tokio::test]
    async fn renders_wrapped_block_and_emits_one_recall_event() {
        let mem = FixtureMemory::with(vec![entry(
            "user_preference",
            "prefers concise answers",
            MemoryCategory::Core,
            Some(0.9),
        )]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "how should I answer",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(context.starts_with(MEMORY_CONTEXT_OPEN));
        assert!(context.contains("user_preference: prefers concise answers"));
        assert!(context.ends_with(&format!("{MEMORY_CONTEXT_CLOSE}\n\n")));
        assert_eq!(observer.recalls.lock().as_slice(), &[(1, true)]);
    }

    #[tokio::test]
    async fn recall_event_carries_the_turn_correlation_triple() {
        let mem = FixtureMemory::with(vec![entry(
            "user_preference",
            "prefers concise answers",
            MemoryCategory::Core,
            Some(0.9),
        )]);
        let observer = RecordingObserver::default();

        let _ = render_memory_context(
            &mem,
            &observer,
            "how should I answer",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: Some("default"),
                turn_id: "turn-42",
                channel_name: "cli",
            },
        )
        .await;

        let events = observer.events.lock();
        match events
            .iter()
            .find(|e| matches!(e, ObserverEvent::MemoryRecall { .. }))
            .expect("render_memory_context must emit MemoryRecall")
        {
            ObserverEvent::MemoryRecall {
                channel,
                agent_alias,
                turn_id,
                ..
            } => {
                assert_eq!(channel.as_deref(), Some("cli"));
                assert_eq!(agent_alias.as_deref(), Some("default"));
                assert_eq!(turn_id.as_deref(), Some("turn-42"));
            }
            _ => unreachable!(),
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ObserverEvent::MemoryRecall { .. }))
                .count(),
            1,
            "exactly one recall event per turn — the #8619 contract"
        );
    }

    #[tokio::test]
    async fn empty_recall_renders_nothing_but_still_emits_the_event() {
        let mem = FixtureMemory::with(vec![]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "anything",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(context.is_empty());
        assert_eq!(observer.recalls.lock().as_slice(), &[(0, true)]);
    }

    #[tokio::test]
    async fn render_memory_context_cleans_and_bounds_attachment_preview_query() {
        let preview = "attachment preview repeated token ".repeat(1_500);
        let raw = format!(
            "summarize this file\n[Document: notes.txt] /tmp/lark_files/notes.txt\n[FILE:notes.txt]\n```txt\n{preview}\n```"
        );
        let mem = FixtureMemory::with(vec![]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            &raw,
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(context.is_empty());
        let queries = mem.recorded_queries.lock();
        assert_eq!(queries.as_slice(), &["summarize this file".to_string()]);
        assert!(queries[0].chars().count() <= MAX_MEMORY_RECALL_QUERY_CHARS);
    }

    #[tokio::test]
    async fn attachment_only_message_skips_backend_recall_and_emits_event() {
        let mem = FixtureMemory::with(vec![entry(
            "old_fact",
            "unrelated recent memory",
            MemoryCategory::Core,
            Some(0.9),
        )]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "[Document: notes.txt] /tmp/lark_files/notes.txt\n[FILE:notes.txt]\n```txt\nhello\n```",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(
            context.is_empty(),
            "attachment-only turn must not inject unrelated memories: {context}"
        );
        assert_eq!(
            mem.recalls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "backend recall/recent-entry path must be skipped"
        );
        assert_eq!(observer.recalls.lock().as_slice(), &[(0, true)]);
    }

    #[test]
    fn memory_recall_query_strips_giant_attachment_preview() {
        let repeated = "attachment preview repeated token ".repeat(1_500);
        let raw = format!(
            "summarize this file\n[Document: notes.txt] /tmp/lark_files/notes.txt\n[FILE:notes.txt]\n```txt\n{repeated}\n```"
        );
        let query = memory_recall_query(&raw);
        assert_eq!(query, "summarize this file");
        assert!(!query.contains("/tmp/lark_files/notes.txt"));
        assert!(!query.contains("attachment preview repeated token"));
    }

    #[test]
    fn memory_recall_query_strips_embedded_fences_in_markdown_preview() {
        let raw = "summarize this\n[FILE:readme.md]\n```md\n# Title\n```rust\nlet x = 1;\n```\nsecret trailing attachment text\n```";
        let query = memory_recall_query(raw);
        assert_eq!(query, "summarize this");
        assert!(!query.contains("secret trailing attachment text"));
    }

    #[test]
    fn memory_recall_query_handles_long_and_tilde_embedded_fences() {
        let long_fence = "summarize\n[FILE:doc.md]\n```md\n````md\n```rust\nlet x = 1;\n```\n````\n```\nfollow up";
        assert_eq!(memory_recall_query(long_fence), "summarize follow up");
        let tilde_fence =
            "summarize\n[FILE:doc.md]\n```md\n~~~rust\nlet x = 1;\n~~~\n```\nfollow up";
        assert_eq!(memory_recall_query(tilde_fence), "summarize follow up");
    }

    #[test]
    fn memory_recall_query_preserves_follow_up_question_after_preview() {
        let raw = "summarize this\n[FILE:readme.md]\n```md\n# Title\n```rust\nlet x = 1;\n```\nsecret preview body\n```\nwhat does the snippet mean?\n```sql\nSELECT 1;\n```";
        let query = memory_recall_query(raw);
        assert!(query.contains("what does the snippet mean?"));
        assert!(query.contains("SELECT 1;"));
        assert!(!query.contains("secret preview body"));
    }

    #[test]
    fn memory_recall_query_caps_plain_oversized_message() {
        let raw = "word ".repeat(10_000);
        let query = memory_recall_query(&raw);
        assert!(query.chars().count() <= MAX_MEMORY_RECALL_QUERY_CHARS);
        assert!(query.split_whitespace().count() > 0);
    }

    #[test]
    fn memory_recall_query_drops_malformed_preview_tail() {
        // Each header opens a fence with no bare closing fence. Dropping the
        // malformed tail stops on the first unmatched header so preview bytes
        // never leak and later headers are not rescanned.
        let raw = format!("prefix text\n{}", "[FILE:x]\n```txt\n".repeat(20_000));
        let query = memory_recall_query(&raw);
        assert_eq!(query, "prefix text");
        assert!(memory_recall_query(&"[FILE:x]\n```txt\n".repeat(20_000)).is_empty());
    }

    #[test]
    fn memory_recall_query_skips_attachment_only_markers() {
        assert!(memory_recall_query("[IMAGE:data:image/png;base64,AAAA]").is_empty());
        assert!(memory_recall_query("[Document: report.pdf] /tmp/files/report.pdf").is_empty());
    }

    #[test]
    fn memory_recall_query_preserves_same_line_question_after_document_marker() {
        assert_eq!(
            memory_recall_query("[Document: report.pdf] /tmp/media/report.pdf summarize this"),
            "summarize this"
        );
        assert_eq!(
            memory_recall_query("[DOCUMENT:https://example.com/report.pdf] Ecco il file."),
            "Ecco il file."
        );
        assert_eq!(
            memory_recall_query("Before [DOCUMENT:/doc.pdf] middle [PHOTO:/p.jpg] after"),
            "Before middle after"
        );
        assert_eq!(
            memory_recall_query("[Document: report.pdf] /tmp/uploads/sha256_abc.pdf my report.pdf"),
            "my report.pdf"
        );
    }

    #[test]
    fn memory_recall_query_strips_document_path_with_spaces_in_filename() {
        assert!(
            memory_recall_query(
                "[Document: annual report.pdf] /tmp/telegram_files/annual report.pdf"
            )
            .is_empty()
        );
        assert_eq!(
            memory_recall_query(
                "[Document: annual report.pdf] /tmp/telegram_files/annual report.pdf summarize this"
            ),
            "summarize this"
        );
        assert_eq!(
            memory_recall_query(
                "[Document: annual report.pdf] /tmp/telegram_files/12345_annual report.pdf what changed?"
            ),
            "what changed?"
        );
    }

    #[test]
    fn memory_recall_query_bounds_repeated_single_line_document_markers() {
        let prose_repeated = "[Document:x] prose ".repeat(20_000);
        let query = memory_recall_query(&prose_repeated);
        assert!(query.starts_with("prose prose"));
        assert!(query.chars().count() <= MAX_MEMORY_RECALL_QUERY_CHARS);

        let path_repeated = "[Document:x] /tmp/other ".repeat(20_000);
        assert!(memory_recall_query(&path_repeated).is_empty());
    }

    #[test]
    fn memory_recall_query_ignores_indented_fences_and_inline_backtick_spans_in_preview() {
        let indented = "ask\n[FILE:doc.md]\n```md\n    ```\nstill inside preview\n```\nfollow up";
        assert_eq!(memory_recall_query(indented), "ask follow up");

        let inline_span =
            "ask\n[FILE:doc.md]\n```md\n```inline_code```\nstill inside preview\n```\nfollow up";
        assert_eq!(memory_recall_query(inline_span), "ask follow up");
    }

    #[test]
    fn memory_recall_query_has_no_trailing_space_at_char_cap() {
        let prefix = "a".repeat(MAX_MEMORY_RECALL_QUERY_CHARS - 1);
        let raw = format!("{prefix} next");
        let query = memory_recall_query(&raw);
        assert_eq!(query.chars().count(), MAX_MEMORY_RECALL_QUERY_CHARS - 1);
        assert!(!query.ends_with(' '));
    }

    #[tokio::test]
    async fn recall_failure_is_swallowed_and_reported_unsuccessful() {
        let mem = FixtureMemory::failing();
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "anything",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(context.is_empty());
        assert_eq!(observer.recalls.lock().as_slice(), &[(0, false)]);
    }

    fn test_turn() -> TurnMeta<'static> {
        TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "t",
            channel_name: "test",
        }
    }

    /// The turn's own input, autosaved before recall, as the CLI stores it.
    fn autosaved_input(key: &str) -> MemoryEntry {
        entry(
            key,
            "list the quasarwidget codes please",
            MemoryCategory::Conversation,
            None,
        )
    }

    #[tokio::test]
    async fn autosaved_input_does_not_displace_the_only_recall_slot() {
        // With limit 1 the autosaved input ranked first took the only
        // slot, was dropped by the renderer, and the block came out empty.
        let mem = FixtureMemory::ranked(vec![
            autosaved_input("user_msg_1"),
            entry(
                "probe_alpha",
                "quasarwidget code ALPHA",
                MemoryCategory::Core,
                None,
            ),
        ]);
        let cfg = MemoryInjectConfig {
            limit: 1,
            ..Default::default()
        };

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "list the quasarwidget codes please",
            &[],
            &cfg,
            false,
            test_turn(),
        )
        .await;

        assert!(
            context.contains("probe_alpha: quasarwidget code ALPHA"),
            "{context}"
        );
        assert_eq!(mem.recorded_limits.lock().as_slice(), &[1, 2]);
    }

    #[tokio::test]
    async fn failed_refill_keeps_the_rows_already_recalled() {
        // The first page holds the autosaved input and four facts, so a
        // refill is requested. When that refill fails, the facts the first
        // page found are still injected instead of losing the whole scope.
        let mem = FixtureMemory {
            fail_from_call: 1,
            ..FixtureMemory::ranked(vec![
                autosaved_input("user_msg_1"),
                entry("a", "alpha fact", MemoryCategory::Core, None),
                entry("b", "bravo fact", MemoryCategory::Core, None),
                entry("c", "charlie fact", MemoryCategory::Core, None),
                entry("d", "delta fact", MemoryCategory::Core, None),
                entry("e", "echo fact", MemoryCategory::Core, None),
            ])
        };
        let cfg = MemoryInjectConfig {
            limit: 5,
            ..Default::default()
        };

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            test_turn(),
        )
        .await;

        for fact in ["alpha", "bravo", "charlie", "delta"] {
            assert!(context.contains(&format!("{fact} fact")), "{context}");
        }
        assert!(!context.contains("echo fact"), "{context}");
        assert_eq!(mem.recorded_limits.lock().as_slice(), &[5, 6]);
    }

    #[tokio::test]
    async fn refill_is_skipped_when_every_recalled_row_is_injectable() {
        let mem = FixtureMemory::ranked(vec![
            entry("a", "alpha fact", MemoryCategory::Core, None),
            entry("b", "bravo fact", MemoryCategory::Core, None),
            autosaved_input("user_msg_1"),
        ]);
        let cfg = MemoryInjectConfig {
            limit: 2,
            ..Default::default()
        };

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            test_turn(),
        )
        .await;

        assert!(context.contains("a: alpha fact") && context.contains("b: bravo fact"));
        assert_eq!(mem.recorded_limits.lock().as_slice(), &[2]);
    }

    #[tokio::test]
    async fn refill_rounds_are_bounded() {
        let mut rows: Vec<MemoryEntry> = (0..8)
            .map(|i| autosaved_input(&format!("user_msg_{i}")))
            .collect();
        rows.push(entry("fact", "late fact", MemoryCategory::Core, None));
        let mem = FixtureMemory::ranked(rows);
        let cfg = MemoryInjectConfig {
            limit: 1,
            ..Default::default()
        };

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            test_turn(),
        )
        .await;

        assert!(context.is_empty(), "{context}");
        assert_eq!(mem.recorded_limits.lock().as_slice(), &[1, 2, 3]);
    }

    #[tokio::test]
    async fn refilled_recall_keeps_at_most_the_limit() {
        // A backend that returns more rows than asked: after a refill only
        // `limit` injectable rows are kept, so the block never exceeds it.
        let mem = FixtureMemory::with(vec![
            autosaved_input("user_msg_1"),
            entry("a", "alpha fact", MemoryCategory::Core, None),
            entry("b", "bravo fact", MemoryCategory::Core, None),
        ]);
        let cfg = MemoryInjectConfig {
            limit: 1,
            ..Default::default()
        };

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            test_turn(),
        )
        .await;

        assert!(context.contains("a: alpha fact"), "{context}");
        assert!(!context.contains("bravo fact"), "{context}");
    }

    #[tokio::test]
    async fn rerank_path_does_not_refill() {
        let mem = FixtureMemory::ranked(vec![
            autosaved_input("user_msg_1"),
            entry("a", "alpha fact", MemoryCategory::Core, None),
        ]);
        let cfg = MemoryInjectConfig {
            limit: 1,
            rerank_enabled: true,
            candidate_multiplier: 4,
            ..Default::default()
        };

        render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            test_turn(),
        )
        .await;

        assert_eq!(mem.recorded_limits.lock().len(), 1);
    }

    #[tokio::test]
    async fn exclude_conversation_drops_only_conversation_entries() {
        let mem = FixtureMemory::with(vec![
            entry(
                "chat",
                "said hi earlier",
                MemoryCategory::Conversation,
                None,
            ),
            entry("fact", "server is prod-3", MemoryCategory::Core, None),
        ]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "query",
            &[],
            &MemoryInjectConfig::default(),
            true,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(!context.contains("said hi earlier"));
        assert!(context.contains("fact: server is prod-3"));
    }

    #[tokio::test]
    async fn uniform_skip_set_filters_poisoned_entries() {
        let mem = FixtureMemory::with(vec![
            entry(
                "matrix_room_history",
                "transcript blob",
                MemoryCategory::Core,
                None,
            ),
            entry("photo", "see [IMAGE:abc123]", MemoryCategory::Core, None),
            entry(
                "stale_tool",
                "<tool_result>old output</tool_result>",
                MemoryCategory::Core,
                None,
            ),
            entry("clip", "see [VIDEO:fixture]", MemoryCategory::Core, None),
            entry("[VIDEO:fixture]", "clip label", MemoryCategory::Core, None),
            entry("split [VIDEO", "fixture]", MemoryCategory::Core, None),
            entry("[IMAGE:fixture]", "photo label", MemoryCategory::Core, None),
            entry("split [IMAGE", "fixture]", MemoryCategory::Core, None),
            entry("format [VIDEO]", "plain text", MemoryCategory::Core, None),
            entry("keeper", "real knowledge", MemoryCategory::Core, None),
        ]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "query",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(!context.contains("transcript blob"));
        assert!(!context.contains("[IMAGE:"));
        assert!(!context.contains("[VIDEO:"));
        assert!(!context.contains("<tool_result"));
        assert!(context.contains("format [VIDEO]: plain text"));
        assert!(context.contains("keeper: real knowledge"));
    }

    #[tokio::test]
    async fn relevance_filter_drops_low_scores_and_keeps_unscored() {
        let mem = FixtureMemory::with(vec![
            entry("low", "barely related", MemoryCategory::Core, Some(0.1)),
            entry("high", "very related", MemoryCategory::Core, Some(0.9)),
            entry("unscored", "keyword backend", MemoryCategory::Core, None),
        ]);
        let observer = RecordingObserver::default();

        let cfg = MemoryInjectConfig {
            min_relevance_score: 0.5,
            ..Default::default()
        };
        let context = render_memory_context(
            &mem,
            &observer,
            "query",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(!context.contains("barely related"));
        assert!(context.contains("high: very related"));
        assert!(context.contains("unscored: keyword backend"));
    }

    #[tokio::test]
    async fn budgets_cap_entry_count_and_truncate_long_content() {
        let long = "x".repeat(900);
        let mem = FixtureMemory::with(vec![
            entry("a", &long, MemoryCategory::Core, None),
            entry("b", "two", MemoryCategory::Core, None),
            entry("c", "three", MemoryCategory::Core, None),
            entry("d", "four", MemoryCategory::Core, None),
            entry("e", "five", MemoryCategory::Core, None),
        ]);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "query",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        // Entry cap: 4 of the 5 render.
        assert!(context.contains("d: four"));
        assert!(!context.contains("e: five"));
        // Per-entry cap: the 900-char content is ellipsis-truncated.
        assert!(context.contains("..."));
        assert!(!context.contains(&long));
    }

    #[tokio::test]
    async fn total_budget_stops_before_overflowing() {
        let chunk = "y".repeat(700);
        let mem = FixtureMemory::with(vec![
            entry("a", &chunk, MemoryCategory::Core, None),
            entry("b", &chunk, MemoryCategory::Core, None),
            entry("c", &chunk, MemoryCategory::Core, None),
        ]);
        let observer = RecordingObserver::default();

        let cfg = MemoryInjectConfig {
            max_total_chars: 1_500,
            ..Default::default()
        };
        let context = render_memory_context(
            &mem,
            &observer,
            "query",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(context.contains("] a: "));
        assert!(context.contains("] b: "));
        assert!(!context.contains("] c: "));
    }

    #[tokio::test]
    async fn multi_session_recall_dedups_by_key_in_order() {
        let mut by_session = HashMap::new();
        by_session.insert(
            Some("history".to_string()),
            vec![
                entry("shared", "from history scope", MemoryCategory::Core, None),
                entry("only_first", "h", MemoryCategory::Core, None),
            ],
        );
        by_session.insert(
            Some("sender".to_string()),
            vec![
                entry("shared", "from sender scope", MemoryCategory::Core, None),
                entry("only_sender", "s", MemoryCategory::Core, None),
            ],
        );
        let mem = FixtureMemory::with_sessions(by_session);
        let observer = RecordingObserver::default();

        let context = render_memory_context(
            &mem,
            &observer,
            "query",
            &[Some("history"), Some("sender")],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        // First scope wins the duplicate key; both uniques render; one event.
        assert!(context.contains("shared: from history scope"));
        assert!(!context.contains("from sender scope"));
        assert!(context.contains("only_first: h"));
        assert!(context.contains("only_sender: s"));
        assert_eq!(observer.recalls.lock().as_slice(), &[(3, true)]);
    }

    /// Injection-path smoke for the retrieval decorator: when the turn's
    /// memory handle is pipeline-wrapped (as `create_memory_for_agent` now
    /// builds it), each renderer recall reaches the scoped backend and the
    /// rendered block remains unchanged.
    #[tokio::test]
    async fn recall_routes_through_retrieval_pipeline_decorator() {
        let fixture = std::sync::Arc::new(FixtureMemory::with(vec![entry(
            "fact",
            "server is prod-3",
            MemoryCategory::Core,
            Some(0.9),
        )]));
        let pipeline = zeroclaw_memory::RetrievalPipeline::new(
            fixture.clone() as std::sync::Arc<dyn Memory>,
            zeroclaw_memory::RetrievalConfig::default(),
        );
        let observer = RecordingObserver::default();

        let first = render_memory_context(
            &pipeline,
            &observer,
            "which server",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        let second = render_memory_context(
            &pipeline,
            &observer,
            "which server",
            &[],
            &MemoryInjectConfig::default(),
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert!(first.contains("fact: server is prod-3"));
        assert_eq!(
            first, second,
            "direct backend recall must render identically"
        );
        assert_eq!(
            fixture.recalls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "each render must reach the backend through the decorator"
        );
        assert_eq!(
            observer.recalls.lock().as_slice(),
            &[(1, true), (1, true)],
            "both renders emit a MemoryRecall event"
        );
    }

    /// Real SQLite, its production decorators, and the default rerank-off
    /// renderer: generic recall remains archival; prompt slots belong to facts.
    #[tokio::test]
    async fn sqlite_autosaves_do_not_crowd_out_prompt_facts() {
        use std::sync::Arc;
        use zeroclaw_memory::{
            AgentScopedMemory, AuditedMemory, RetrievalConfig, RetrievalPipeline, ScannedMemory,
            SqliteMemory,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let sqlite = SqliteMemory::new("prompt-regression", tmp.path()).unwrap();
        let own = sqlite.ensure_agent_uuid("own").await.unwrap();
        let other = sqlite.ensure_agent_uuid("other").await.unwrap();
        let scanned = ScannedMemory::new(
            sqlite,
            &zeroclaw_config::schema::MemoryPolicyConfig::default(),
        );
        let audited = AuditedMemory::new(scanned, tmp.path()).unwrap();
        let storage: Arc<dyn Memory> = Arc::new(audited);
        let scoped: Arc<dyn Memory> = Arc::new(AgentScopedMemory::new(
            storage.clone(),
            own,
            Vec::<String>::new(),
        ));
        let memory = RetrievalPipeline::new(
            scoped,
            RetrievalConfig {
                cache_enabled: true,
                ..RetrievalConfig::default()
            },
        );
        let cfg = MemoryInjectConfig::from_memory_config(
            &zeroclaw_config::schema::MemoryConfig::default(),
            5,
            &[],
        );
        assert_eq!(cfg.min_relevance_score, 0.4);
        assert!(!cfg.rerank_enabled);
        assert_eq!(cfg.limit, 5);
        let session = Some("prompt-session");
        let fact = "orchid prefers shade";
        memory
            .store("plant_fact", fact, MemoryCategory::Core, session)
            .await
            .unwrap();
        let mut keys = Vec::new();
        // Exceed scanner refill (5 * 4) and SQLite FTS overfetch (20 * 2).
        for _ in 0..48 {
            let key = format!("user_msg_{}", uuid::Uuid::new_v4());
            memory
                .store(
                    &key,
                    "orchid orchid orchid",
                    MemoryCategory::Conversation,
                    session,
                )
                .await
                .unwrap();
            keys.push(key);
        }
        memory
            .store(
                "other_session_fact",
                "orchid secret session",
                MemoryCategory::Core,
                Some("other-session"),
            )
            .await
            .unwrap();
        storage
            .store_with_agent(
                "other_agent_fact",
                "orchid secret agent",
                MemoryCategory::Core,
                session,
                None,
                None,
                Some(&other),
            )
            .await
            .unwrap();

        // Prime the generic cache with genuinely crowded results. This is not
        // a fixture that assumes insertion order is the backend's ranking.
        let crowded = Memory::recall(&memory, "orchid", cfg.limit, session, None, None)
            .await
            .unwrap();
        assert_eq!(crowded.len(), cfg.limit);
        assert!(
            crowded
                .iter()
                .all(|e| zeroclaw_memory::is_user_autosave_key(&e.key))
        );
        let pool = Memory::recall(&memory, "orchid", 40, session, None, None)
            .await
            .unwrap();
        assert_eq!(pool.len(), 40);
        assert!(
            pool.iter()
                .all(|e| zeroclaw_memory::is_user_autosave_key(&e.key))
        );
        let all = Memory::recall(&memory, "orchid", 64, session, None, None)
            .await
            .unwrap();
        let fact_score = all
            .iter()
            .find(|e| e.key == "plant_fact")
            .unwrap()
            .score
            .unwrap();
        assert!(
            fact_score >= cfg.min_relevance_score,
            "fact must pass production floor: {fact_score}"
        );
        assert_eq!(
            all.iter()
                .filter(|e| zeroclaw_memory::is_user_autosave_key(&e.key)
                    && e.score.unwrap() > fact_score)
                .count(),
            48
        );

        assert!(
            memory
                .recall_for_prompt_for_agents(&[&other], "orchid", cfg.limit, session)
                .await
                .unwrap()
                .is_empty()
        );
        let recent = memory
            .recall_for_prompt("*", cfg.limit, session)
            .await
            .unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].key, "plant_fact");
        let observer = RecordingObserver::default();
        for _ in 0..2 {
            let context = render_memory_context(
                &memory,
                &observer,
                "orchid",
                &[session],
                &cfg,
                false,
                TurnMeta {
                    parent_agent_alias: None,
                    agent_alias: Some("own"),
                    turn_id: "prompt-test",
                    channel_name: "test",
                },
            )
            .await;
            assert!(
                context.contains("plant_fact: orchid prefers shade"),
                "{context}"
            );
            assert!(!context.contains("user_msg"));
            assert!(!context.contains("orchid orchid orchid"));
            assert!(!context.contains("other_session_fact"));
            assert!(!context.contains("other_agent_fact"));
        }
        assert_eq!(
            Memory::recall(&memory, "orchid", cfg.limit, session, None, None)
                .await
                .unwrap()
                .iter()
                .map(|e| &e.key)
                .collect::<Vec<_>>(),
            crowded.iter().map(|e| &e.key).collect::<Vec<_>>()
        );
        for key in keys {
            let saved = memory.get(&key).await.unwrap().unwrap();
            assert_eq!(saved.content, "orchid orchid orchid");
            assert_eq!(saved.session_id.as_deref(), session);
        }
        let scope = zeroclaw_api::memory_traits::PrincipalScope::new("private-owner-é")
            .with_agent(Some("own".into()))
            .with_namespace(Some("notes".into()))
            .with_tenant(Some("tenant".into()));
        let private = zeroclaw_memory::PrincipalPlaneMemory::new(storage.clone(), scope.clone());
        private
            .store(
                "private_fact",
                "orchid prefers shade privately",
                MemoryCategory::Core,
                session,
            )
            .await
            .unwrap();
        // Ensure private recent-order candidates strictly postdate the fact.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let mut private_keys = Vec::new();
        for _ in 0..48 {
            let key = format!("user_msg_{}", uuid::Uuid::new_v4());
            private
                .store(
                    &key,
                    "orchid private raw message",
                    MemoryCategory::Conversation,
                    session,
                )
                .await
                .unwrap();
            private_keys.push(key);
        }
        private
            .store(
                "other_private_session",
                "orchid other session",
                MemoryCategory::Core,
                Some("other-session"),
            )
            .await
            .unwrap();
        let foreign = zeroclaw_memory::PrincipalPlaneMemory::new(
            storage.clone(),
            zeroclaw_api::memory_traits::PrincipalScope::new("foreign-owner"),
        );
        foreign
            .store(
                "foreign_private_fact",
                "orchid other owner",
                MemoryCategory::Core,
                session,
            )
            .await
            .unwrap();
        let crowded = private
            .recall("orchid", 40, session, None, None)
            .await
            .unwrap();
        assert_eq!(crowded.len(), 40);
        assert!(
            crowded
                .iter()
                .all(|e| zeroclaw_memory::is_user_autosave_key(&e.key))
        );
        let private_pipeline = RetrievalPipeline::new(
            Arc::new(private),
            RetrievalConfig {
                cache_enabled: true,
                ..RetrievalConfig::default()
            },
        );
        let context = render_memory_context(
            &private_pipeline,
            &observer,
            "orchid",
            &[session],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: Some("own"),
                turn_id: "private-test",
                channel_name: "test",
            },
        )
        .await;
        assert!(
            context.contains("private_fact: orchid prefers shade privately"),
            "{context}"
        );
        assert!(!context.contains("user_msg"));
        assert!(!context.contains("private raw message"));
        assert!(!context.contains("other_private_session"));
        assert!(!context.contains("foreign_private_fact"));
        assert!(!context.contains("plant_fact"));
        for key in private_keys {
            let saved = private_pipeline.get(&key).await.unwrap().unwrap();
            assert_eq!(saved.content, "orchid private raw message");
            assert_eq!(saved.principal_id.as_deref(), Some("private-owner-é"));
            assert_eq!(saved.session_id.as_deref(), session);
        }
        let still_crowded = Memory::recall(&private_pipeline, "orchid", 5, session, None, None)
            .await
            .unwrap();
        assert_eq!(still_crowded.len(), 5);
        assert!(
            still_crowded
                .iter()
                .all(|e| zeroclaw_memory::is_user_autosave_key(&e.key))
        );
        for wrong_scope in [
            scope.clone().with_agent(Some("other".into())),
            scope.clone().with_namespace(Some("other".into())),
            scope.clone().with_tenant(Some("other".into())),
        ] {
            let wrong = zeroclaw_memory::PrincipalPlaneMemory::new(storage.clone(), wrong_scope);
            assert!(
                wrong
                    .recall_for_prompt("orchid", 5, session)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    // -- rerank stage + injection goldens --------------------------------

    fn scored_entry(
        key: &str,
        content: &str,
        category: MemoryCategory,
        score: Option<f64>,
        importance: Option<f64>,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> MemoryEntry {
        MemoryEntry {
            principal_id: None,
            timestamp: timestamp.to_rfc3339(),
            importance,
            ..entry(key, content, category, score)
        }
    }

    #[tokio::test]
    async fn the_age_gate_drops_entries_stored_too_long_before_the_turn() {
        let now = chrono::Utc::now();
        let pool = vec![
            scored_entry(
                "fresh",
                "fresh fact",
                MemoryCategory::Core,
                Some(0.9),
                None,
                now,
            ),
            scored_entry(
                "old",
                "old fact",
                MemoryCategory::Core,
                Some(0.9),
                None,
                now - chrono::Duration::days(20),
            ),
        ];
        let render = |max_age_days: Option<u32>| {
            let mem = FixtureMemory::with(pool.clone());
            async move {
                render_memory_context(
                    &mem,
                    &RecordingObserver::default(),
                    "fact",
                    &[],
                    &MemoryInjectConfig {
                        max_age_days,
                        ..Default::default()
                    },
                    false,
                    TurnMeta {
                        parent_agent_alias: None,
                        agent_alias: None,
                        turn_id: "t",
                        channel_name: "test",
                    },
                )
                .await
            }
        };

        let gated = render(Some(14)).await;
        assert!(gated.contains("fresh: fresh fact"), "{gated}");
        assert!(!gated.contains("old: old fact"), "{gated}");

        let ungated = render(None).await;
        assert!(ungated.contains("old: old fact"), "{ungated}");
    }

    #[tokio::test]
    async fn the_age_gate_keeps_a_fresh_markdown_daily_note_and_drops_an_expired_one() {
        let today = chrono::Local::now().date_naive();
        let daily = |key: &str, content: &str, days: i64| MemoryEntry {
            timestamp: (today - chrono::Duration::days(days))
                .format("%Y-%m-%d")
                .to_string(),
            ..entry(key, content, MemoryCategory::Daily, Some(0.9))
        };
        let mem = FixtureMemory::with(vec![
            daily("fresh_note", "fresh daily fact", 0),
            daily("old_note", "old daily fact", 20),
        ]);
        let rendered = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "fact",
            &[],
            &MemoryInjectConfig {
                max_age_days: Some(14),
                ..Default::default()
            },
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        assert!(
            rendered.contains("fresh_note: fresh daily fact"),
            "{rendered}"
        );
        assert!(!rendered.contains("old_note: old daily fact"), "{rendered}");
    }

    /// The golden fixture corpus: a near-duplicate pair (single-entry pools
    /// cannot distinguish the rerank arm), a Conversation entry, a stale
    /// scored entry old enough for time decay to drop it, and an autosave
    /// key the skip set filters on every arm. Recall order is fixture order.
    fn golden_corpus(now: chrono::DateTime<chrono::Utc>) -> Vec<MemoryEntry> {
        vec![
            scored_entry(
                "alpha",
                "deploy target is prod-cluster-3",
                MemoryCategory::Core,
                Some(0.9),
                Some(0.8),
                now,
            ),
            scored_entry(
                "alpha_dup",
                "deploy target is prod-cluster-3 for staging",
                MemoryCategory::Core,
                Some(0.85),
                Some(0.1),
                now,
            ),
            scored_entry(
                "beta",
                "team standup moved to 0930",
                MemoryCategory::Daily,
                Some(0.7),
                Some(0.5),
                now,
            ),
            scored_entry(
                "chat",
                "user said hello",
                MemoryCategory::Conversation,
                None,
                None,
                now,
            ),
            scored_entry(
                "stale",
                "quarterly report workflow uses legacy tool",
                MemoryCategory::Daily,
                Some(0.6),
                Some(0.4),
                now - chrono::Duration::days(60),
            ),
            scored_entry(
                "user_msg_9",
                "raw autosave user message",
                MemoryCategory::Core,
                Some(0.99),
                None,
                now,
            ),
        ]
    }

    /// Resolve the injection policy for `origin` and render against it,
    /// mirroring the engine's policy-then-render wiring.
    async fn render_for_origin(
        origin: TurnOrigin,
        has_session: bool,
        suppress: bool,
        mem: &FixtureMemory,
        cfg: &MemoryInjectConfig,
    ) -> String {
        match resolve_inject_policy(origin, has_session, suppress) {
            InjectPolicy::Skip => String::new(),
            InjectPolicy::Inject {
                exclude_conversation,
            } => {
                render_memory_context(
                    mem,
                    &RecordingObserver::default(),
                    "query",
                    &[],
                    cfg,
                    exclude_conversation,
                    TurnMeta {
                        parent_agent_alias: None,
                        agent_alias: None,
                        turn_id: "t",
                        channel_name: "test",
                    },
                )
                .await
            }
        }
    }

    // Flags-off goldens: captured from the pre-rerank renderer's behavior on
    // the corpus (decay drops `stale`, the skip set drops `user_msg_9`, the
    // near-duplicate pair renders twice, recall order is preserved). Later
    // pipeline stages re-prove against these.
    const GOLDEN_FULL: &str = "[Memory context]\n\
        - [from {today}] alpha: deploy target is prod-cluster-3\n\
        - [from {today}] alpha_dup: deploy target is prod-cluster-3 for staging\n\
        - [from {today}] beta: team standup moved to 0930\n\
        - [from {today}] chat: user said hello\n\
        [/Memory context]\n\n";
    const GOLDEN_NO_CONVERSATION: &str = "[Memory context]\n\
        - [from {today}] alpha: deploy target is prod-cluster-3\n\
        - [from {today}] alpha_dup: deploy target is prod-cluster-3 for staging\n\
        - [from {today}] beta: team standup moved to 0930\n\
        [/Memory context]\n\n";
    // Entry-count cap: unaffected by the date stamp.
    const GOLDEN_TIGHT_ENTRY_BUDGET: &str = "[Memory context]\n\
        - [from {today}] alpha: deploy target is prod-cluster-3\n\
        - [from {today}] alpha_dup: deploy target is prod-cluster-3 for staging\n\
        [/Memory context]\n\n";
    // Character cap: the date stamp is charged to `max_total_chars` like any
    // other part of the line, so the 100-char budget fits one entry where it
    // fitted two; this golden pins that cost.
    const GOLDEN_TIGHT_CHAR_BUDGET: &str = "[Memory context]\n\
        - [from {today}] alpha: deploy target is prod-cluster-3\n\
        [/Memory context]\n\n";
    // Rerank arm on the same corpus: the blend re-sorts, MMR demotes the
    // near-duplicate to the tail, the trim drops the unscored Conversation
    // entry, and `stale` survives (the blend's recency factor replaces the
    // decay drop). Divergence from the flags-off goldens is the point.
    const GOLDEN_RERANK: &str = "[Memory context]\n\
        - [from {today}] alpha: deploy target is prod-cluster-3\n\
        - [from {today}] beta: team standup moved to 0930\n\
        - [from {stale}] stale: quarterly report workflow uses legacy tool\n\
        - [from {today}] alpha_dup: deploy target is prod-cluster-3 for staging\n\
        [/Memory context]\n\n";
    // Conversation exclusion is an eligibility boundary, so it runs before
    // duplicate collapse and MMR. Once the ineligible rows are removed, this
    // fixture is below the advanced-strategy threshold and keeps blend order.
    const GOLDEN_RERANK_NO_CONVERSATION: &str = "[Memory context]\n\
        - [from {today}] alpha: deploy target is prod-cluster-3\n\
        - [from {today}] alpha_dup: deploy target is prod-cluster-3 for staging\n\
        - [from {today}] beta: team standup moved to 0930\n\
        - [from {stale}] stale: quarterly report workflow uses legacy tool\n\
        [/Memory context]\n\n";

    #[tokio::test]
    async fn injection_goldens_across_origin_budget_and_flags() {
        let flags_off = MemoryInjectConfig::from_memory_config(
            &zeroclaw_config::schema::MemoryConfig::default(),
            DEFAULT_RECALL_LIMIT,
            &[],
        );
        let rerank_on = MemoryInjectConfig::from_memory_config(
            &zeroclaw_config::schema::MemoryConfig {
                rerank_enabled: true,
                rerank_strategy: "mmr".into(),
                ..Default::default()
            },
            DEFAULT_RECALL_LIMIT,
            &[],
        );

        let cases: Vec<(&str, TurnOrigin, bool, bool, MemoryInjectConfig, &str)> = vec![
            (
                "interactive_scoped",
                TurnOrigin::Interactive,
                true,
                false,
                flags_off.clone(),
                GOLDEN_FULL,
            ),
            (
                "channel_unscoped_excludes_conversation",
                TurnOrigin::Channel,
                false,
                false,
                flags_off.clone(),
                GOLDEN_NO_CONVERSATION,
            ),
            (
                "cron_excludes_conversation",
                TurnOrigin::Cron,
                true,
                false,
                flags_off.clone(),
                GOLDEN_NO_CONVERSATION,
            ),
            (
                "daemon_excludes_conversation",
                TurnOrigin::Daemon,
                false,
                false,
                flags_off.clone(),
                GOLDEN_NO_CONVERSATION,
            ),
            (
                "sub_turn_never_injects",
                TurnOrigin::SubTurn,
                true,
                false,
                flags_off.clone(),
                "",
            ),
            // The cron `uses_memory = false` spawn-site opt-out arrives here
            // as `suppress`, so the whole render is skipped.
            (
                "cron_uses_memory_false_suppresses",
                TurnOrigin::Cron,
                true,
                true,
                flags_off.clone(),
                "",
            ),
            (
                "tight_entry_budget",
                TurnOrigin::Interactive,
                true,
                false,
                MemoryInjectConfig {
                    max_entries: 2,
                    ..flags_off.clone()
                },
                GOLDEN_TIGHT_ENTRY_BUDGET,
            ),
            (
                "tight_total_char_budget",
                TurnOrigin::Interactive,
                true,
                false,
                MemoryInjectConfig {
                    max_total_chars: 100,
                    ..flags_off.clone()
                },
                GOLDEN_TIGHT_CHAR_BUDGET,
            ),
            (
                "rerank_on_interactive",
                TurnOrigin::Interactive,
                true,
                false,
                rerank_on.clone(),
                GOLDEN_RERANK,
            ),
            (
                "rerank_on_cron",
                TurnOrigin::Cron,
                true,
                false,
                rerank_on.clone(),
                GOLDEN_RERANK_NO_CONVERSATION,
            ),
        ];

        // One clock for the fixture and the expectations, so the recall
        // stamps cannot straddle a UTC midnight mid-test.
        let now = chrono::Utc::now();
        let today = now.format("%Y-%m-%d").to_string();
        let stale = (now - chrono::Duration::days(60))
            .format("%Y-%m-%d")
            .to_string();

        for (name, origin, has_session, suppress, cfg, want) in cases {
            let mem = FixtureMemory::with(golden_corpus(now));
            let want = want.replace("{today}", &today).replace("{stale}", &stale);
            let got = render_for_origin(origin, has_session, suppress, &mem, &cfg).await;
            assert_eq!(got, want, "golden mismatch for case {name}");
        }
    }

    #[tokio::test]
    async fn rerank_on_mmr_drops_near_duplicate_and_reorders() {
        let now = chrono::Utc::now();
        let pool = vec![
            scored_entry(
                "a",
                "rust memory scoring pipeline",
                MemoryCategory::Daily,
                Some(0.95),
                None,
                now,
            ),
            scored_entry(
                "b",
                "rust memory scoring pipeline latency",
                MemoryCategory::Daily,
                Some(0.93),
                None,
                now,
            ),
            scored_entry(
                "c",
                "garden tomatoes irrigation calendar",
                MemoryCategory::Daily,
                Some(0.75),
                None,
                now,
            ),
        ];

        // Flags off: the near-duplicate pair renders untouched, recall order.
        let mem = FixtureMemory::with(pool.clone());
        let off = MemoryInjectConfig {
            min_relevance_score: 0.4,
            ..Default::default()
        };
        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "query",
            &[],
            &off,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        assert!(context.contains("] a: "));
        assert!(context.contains("] b: "));
        assert!(context.contains("] c: "));

        // Rerank on with a 2-slot trim: MMR demotes the near-duplicate below
        // the unrelated entry and the trim drops it.
        let mem = FixtureMemory::with(pool);
        let on = MemoryInjectConfig {
            limit: 2,
            min_relevance_score: 0.4,
            rerank_enabled: true,
            candidate_multiplier: 3,
            rerank: rerank::RerankConfig {
                strategy: rerank::RerankStrategy::Mmr { lambda: 0.5 },
                threshold: 2,
                importance_weight: 0.2,
                recency_weight: 0.1,
                min_relevance_score: 0.4,
                final_limit: 2,
                candidate_pool_cap: 6,
            },
            ..Default::default()
        };
        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "query",
            &[],
            &on,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        let a_pos = context.find("] a: ").expect("top entry renders");
        let c_pos = context.find("] c: ").expect("diverse entry renders");
        assert!(a_pos < c_pos, "relevance leader stays first");
        assert!(
            !context.contains("] b: "),
            "near-duplicate must be demoted out of the trimmed set"
        );
    }

    #[tokio::test]
    async fn rerank_gates_candidate_over_fetch() {
        // On: recall over-fetches limit * candidate_multiplier.
        let mem = FixtureMemory::with(vec![]);
        let cfg = MemoryInjectConfig {
            limit: 5,
            rerank_enabled: true,
            candidate_multiplier: 4,
            ..Default::default()
        };
        render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        assert_eq!(mem.recorded_limits.lock().as_slice(), &[20]);

        // Off: the multiplier is inert; recall requests exactly `limit`.
        let mem = FixtureMemory::with(vec![]);
        let cfg = MemoryInjectConfig {
            limit: 5,
            rerank_enabled: false,
            candidate_multiplier: 4,
            ..Default::default()
        };
        render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "q",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        assert_eq!(mem.recorded_limits.lock().as_slice(), &[5]);
    }

    #[tokio::test]
    async fn rerank_bounds_unlimited_recall_sentinel_before_backend_and_scan() {
        let now = chrono::Utc::now();
        let mut pool: Vec<MemoryEntry> = (0..rerank::MAX_CANDIDATE_POOL)
            .map(|i| {
                scored_entry(
                    &format!("bounded_{i:04}"),
                    &format!("unique bounded topic {i} marker_{i}"),
                    MemoryCategory::Daily,
                    Some(0.2 + (i as f64 / 10_000.0)),
                    Some(0.0),
                    now,
                )
            })
            .collect();
        pool.push(scored_entry(
            "out_of_bound_winner",
            "tail candidate should never enter rerank scans",
            MemoryCategory::Core,
            Some(1.0),
            Some(1.0),
            now,
        ));

        let mem = FixtureMemory::with(pool);
        let mut memory = zeroclaw_config::schema::MemoryConfig {
            rerank_enabled: true,
            candidate_multiplier: 20,
            min_relevance_score: 0.0,
            ..Default::default()
        };
        memory.rerank_strategy = "none".into();
        let cfg = MemoryInjectConfig::from_memory_config(&memory, usize::MAX, &[]);

        assert_eq!(cfg.limit, rerank::MAX_CANDIDATE_POOL);
        assert_eq!(cfg.rerank.final_limit, rerank::MAX_CANDIDATE_POOL);
        assert_eq!(cfg.rerank.candidate_pool_cap, rerank::MAX_CANDIDATE_POOL);

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "query",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert_eq!(
            mem.recorded_limits.lock().as_slice(),
            &[rerank::MAX_CANDIDATE_POOL],
            "unlimited profile sentinel must be capped before backend recall"
        );
        assert!(
            !context.contains("out_of_bound_winner"),
            "over-returned tail candidate must be truncated before rerank work"
        );
        assert_eq!(
            context.matches("\n- ").count(),
            DEFAULT_MAX_ENTRIES,
            "renderer entry budget still applies after bounded rerank"
        );
    }

    #[tokio::test]
    async fn rerank_output_still_flows_through_budget_caps() {
        let now = chrono::Utc::now();
        let pool: Vec<MemoryEntry> = (0..6)
            .map(|i| {
                scored_entry(
                    &format!("k{i}"),
                    &format!("distinct topic number {i} zebra{i}"),
                    MemoryCategory::Daily,
                    Some(0.9 - i as f64 * 0.05),
                    None,
                    now,
                )
            })
            .collect();
        let mem = FixtureMemory::with(pool);
        let cfg = MemoryInjectConfig {
            limit: 6,
            rerank_enabled: true,
            candidate_multiplier: 2,
            rerank: rerank::RerankConfig::disabled(6, 0.0),
            ..Default::default()
        };
        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "query",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;
        // Rerank returned 6 candidates; the entry-count budget still caps
        // the rendered block at the default 4.
        assert_eq!(context.matches("\n- ").count(), DEFAULT_MAX_ENTRIES);
    }

    #[test]
    fn from_memory_config_threads_rerank_settings() {
        let mut memory = zeroclaw_config::schema::MemoryConfig::default();
        let cfg = MemoryInjectConfig::from_memory_config(&memory, 7, &[]);
        assert_eq!(cfg.limit, 7);
        assert!((cfg.min_relevance_score - memory.min_relevance_score).abs() < f64::EPSILON);
        assert!(!cfg.rerank_enabled);
        assert_eq!(cfg.candidate_multiplier, memory.candidate_multiplier);
        assert_eq!(cfg.rerank.strategy, rerank::RerankStrategy::None);
        assert_eq!(cfg.rerank.threshold, memory.rerank_threshold);
        assert_eq!(cfg.rerank.final_limit, 7);

        // Strategy parsing is case- and whitespace-tolerant.
        memory.rerank_enabled = true;
        memory.rerank_strategy = " MMR ".into();
        memory.mmr_lambda = 0.6;
        let cfg = MemoryInjectConfig::from_memory_config(&memory, 5, &[]);
        assert!(cfg.rerank_enabled);
        assert_eq!(
            cfg.rerank.strategy,
            rerank::RerankStrategy::Mmr { lambda: 0.6 }
        );

        // Unknown strategies fall back to no advanced rerank.
        memory.rerank_strategy = "llm_judge".into();
        let cfg = MemoryInjectConfig::from_memory_config(&memory, 5, &[]);
        assert_eq!(cfg.rerank.strategy, rerank::RerankStrategy::None);

        // A zero multiplier is clamped so over-fetch never zeroes recall.
        memory.candidate_multiplier = 0;
        let cfg = MemoryInjectConfig::from_memory_config(&memory, 5, &[]);
        assert_eq!(cfg.candidate_multiplier, 1);
    }

    #[test]
    fn from_memory_config_bounds_recall_without_rerank() {
        let memory = zeroclaw_config::schema::MemoryConfig::default();
        assert!(!memory.rerank_enabled);

        let unlimited = MemoryInjectConfig::from_memory_config(&memory, usize::MAX, &[]);
        assert_eq!(unlimited.limit, rerank::MAX_CANDIDATE_POOL);
        assert_eq!(unlimited.rerank.final_limit, rerank::MAX_CANDIDATE_POOL);

        let above_ceiling = MemoryInjectConfig::from_memory_config(&memory, 2_000, &[]);
        assert_eq!(above_ceiling.limit, rerank::MAX_CANDIDATE_POOL);

        let configured = MemoryInjectConfig::from_memory_config(&memory, 9, &[]);
        assert_eq!(configured.limit, 9);
    }

    #[test]
    fn strip_memory_context_preamble_recovers_the_original_user_content() {
        let existing = "what's the weather like";
        let preamble =
            format!("{MEMORY_CONTEXT_OPEN}\n- k: some recalled fact\n{MEMORY_CONTEXT_CLOSE}\n\n");
        let with_preamble = format!("{preamble}{existing}");
        assert_eq!(
            strip_memory_context_preamble(&with_preamble, Some(&preamble)),
            existing,
            "must recover exactly the pre-injection user content"
        );
    }

    #[test]
    fn strip_memory_context_preamble_is_a_no_op_without_a_recorded_preamble() {
        let plain = "no memory preamble here";
        assert_eq!(strip_memory_context_preamble(plain, None), plain);

        // A user message that happens to start with the marker text is left
        // untouched when the caller never recorded injecting a preamble on
        // it — provenance comes from the caller's own record, not the text.
        let looks_like_a_preamble = format!(
            "{MEMORY_CONTEXT_OPEN}\n- k: a user-authored fact\n{MEMORY_CONTEXT_CLOSE}\n\nplease keep this text"
        );
        assert_eq!(
            strip_memory_context_preamble(&looks_like_a_preamble, None),
            looks_like_a_preamble
        );
    }

    #[test]
    fn strip_memory_context_preamble_is_a_no_op_when_the_recorded_preamble_is_not_an_exact_prefix()
    {
        // A pre-injection clone of the message (the ordinary no-trim
        // write-back path keeps one, separate from the buffer the injector
        // actually mutated) never carries the preamble at all, even though a
        // preamble was recorded for *some* message this turn. The exact
        // string match, not a generic marker match, is what keeps this a
        // no-op instead of chewing into unrelated content.
        let clean = "short reply";
        let unrelated_preamble = format!(
            "{MEMORY_CONTEXT_OPEN}\n- k: some other turn's recalled fact\n{MEMORY_CONTEXT_CLOSE}\n\n"
        );
        assert_eq!(
            strip_memory_context_preamble(clean, Some(&unrelated_preamble)),
            clean
        );
    }

    #[test]
    fn strip_memory_context_suffix_recovers_the_original_user_content() {
        let existing = "[2026-12-26 14:00:00 UTC] what's the weather like?\n\n[turn-context] x";
        let suffix =
            format!("\n\n{MEMORY_CONTEXT_OPEN}\n- k: some recalled fact\n{MEMORY_CONTEXT_CLOSE}");
        let with_suffix = format!("{existing}{suffix}");
        assert_eq!(
            strip_memory_context_suffix(&with_suffix, Some(&suffix)),
            existing,
            "must recover exactly the pre-injection user content"
        );
        assert_eq!(strip_memory_context_suffix(&with_suffix, None), with_suffix);
        assert_eq!(
            strip_memory_context_suffix("short reply", Some(&suffix)),
            "short reply"
        );
    }

    /// Regression: a high-scoring but render-ineligible entry must not consume
    /// a final-selection slot. With a five-entry budget and five eligible facts
    /// plus one ineligible top-scored row, the pre-trim eligibility filter lets
    /// all five eligible facts render instead of only four.
    #[tokio::test]
    async fn rerank_eligibility_filter_frees_slots_for_valid_candidates() {
        let now = chrono::Utc::now();
        let pool = vec![
            // Ineligible (`_history` key) yet outranks every fact.
            scored_entry(
                "channel_history",
                "raw transcript blob",
                MemoryCategory::Core,
                Some(0.99),
                Some(1.0),
                now,
            ),
            scored_entry(
                "fact_a",
                "alpha apples",
                MemoryCategory::Core,
                Some(0.9),
                Some(0.5),
                now,
            ),
            scored_entry(
                "fact_b",
                "beta bananas",
                MemoryCategory::Daily,
                Some(0.8),
                Some(0.5),
                now,
            ),
            scored_entry(
                "fact_c",
                "gamma grapes",
                MemoryCategory::Daily,
                Some(0.7),
                Some(0.5),
                now,
            ),
            scored_entry(
                "fact_d",
                "delta dates",
                MemoryCategory::Daily,
                Some(0.6),
                Some(0.5),
                now,
            ),
            scored_entry(
                "fact_e",
                "epsilon elderberry",
                MemoryCategory::Daily,
                Some(0.5),
                Some(0.5),
                now,
            ),
        ];
        let mem = FixtureMemory::with(pool);
        let cfg = MemoryInjectConfig {
            limit: 5,
            min_relevance_score: 0.0,
            max_entries: 5,
            rerank_enabled: true,
            candidate_multiplier: 2,
            rerank: rerank::RerankConfig {
                strategy: rerank::RerankStrategy::None,
                threshold: usize::MAX,
                importance_weight: 0.2,
                recency_weight: 0.1,
                min_relevance_score: 0.0,
                final_limit: 5,
                candidate_pool_cap: 10,
            },
            ..Default::default()
        };

        let context = render_memory_context(
            &mem,
            &RecordingObserver::default(),
            "query",
            &[],
            &cfg,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        assert_eq!(
            context.matches("\n- ").count(),
            5,
            "all five eligible facts fill the budget"
        );
        assert!(
            !context.contains("channel_history"),
            "ineligible row dropped"
        );
        assert!(context.contains("fact_e: epsilon elderberry"));
    }

    /// Composed score-domain regression: current SQLite recall owns BM25
    /// calibration, while this module owns the blend and relevance floor.
    /// Exercise the stock no-embedding backend through the real renderer so
    /// those two layers cannot silently drift back onto incompatible scales.
    #[tokio::test]
    async fn noop_sqlite_bm25_recall_stays_ranked_through_rerank_injection() {
        let tmp = tempfile::TempDir::new().unwrap();
        let memory = zeroclaw_memory::SqliteMemory::new("rerank-bm25", tmp.path()).unwrap();
        assert_eq!(
            memory.embedder_dimensions(),
            0,
            "the regression must exercise the BM25-only recall path"
        );

        memory
            .store(
                "best_match",
                "orbital vault orbital vault passphrase",
                MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();
        memory
            .store(
                "supporting_match",
                "orbital vault maintenance schedule",
                MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();

        let recalled = memory
            .recall("orbital vault", 20, None, None, None)
            .await
            .unwrap();
        assert_eq!(recalled.len(), 2);
        assert!(
            recalled.iter().all(|entry| {
                entry
                    .score
                    .is_some_and(|score| (0.0..=1.0).contains(&score))
            }),
            "the recall boundary must normalize every BM25 score"
        );
        assert!(
            recalled[0].score > recalled[1].score,
            "term-frequency relevance must remain distinguishable"
        );

        let config = zeroclaw_config::schema::MemoryConfig {
            rerank_enabled: true,
            rerank_strategy: "none".into(),
            min_relevance_score: 0.4,
            ..Default::default()
        };
        let inject = MemoryInjectConfig::from_memory_config(&config, 5, &[]);
        let context = render_memory_context(
            &memory,
            &RecordingObserver::default(),
            "orbital vault",
            &[],
            &inject,
            false,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            },
        )
        .await;

        let best = context
            .find("best_match: ")
            .expect("the relevance leader survives the configured floor");
        let supporting = context
            .find("supporting_match: ")
            .expect("the weaker relevant entry survives the configured floor");
        assert!(best < supporting, "BM25 relevance order survives blending");
    }

    // ── external rerank ───────────────────────────────────────────────────

    mod external_rerank {
        use super::*;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        fn meta() -> TurnMeta<'static> {
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: None,
                turn_id: "t",
                channel_name: "test",
            }
        }

        /// Four eligible facts in falling score order, plus entries that must
        /// never reach the endpoint: one under the floor, one Conversation
        /// entry for a turn that excludes them, and one autosave key.
        fn pool(now: chrono::DateTime<chrono::Utc>) -> Vec<MemoryEntry> {
            vec![
                scored_entry(
                    "a",
                    "alpha project budget",
                    MemoryCategory::Daily,
                    Some(0.9),
                    None,
                    now,
                ),
                scored_entry(
                    "b",
                    "bravo supplier invoice",
                    MemoryCategory::Daily,
                    Some(0.8),
                    None,
                    now,
                ),
                scored_entry(
                    "c",
                    "charlie travel booking",
                    MemoryCategory::Daily,
                    Some(0.7),
                    None,
                    now,
                ),
                scored_entry(
                    "d",
                    "delta webinar speakers",
                    MemoryCategory::Daily,
                    Some(0.6),
                    None,
                    now,
                ),
                scored_entry(
                    "low",
                    "echo below the floor",
                    MemoryCategory::Daily,
                    Some(0.05),
                    None,
                    now,
                ),
                scored_entry(
                    "chat",
                    "foxtrot conversation line",
                    MemoryCategory::Conversation,
                    Some(0.95),
                    None,
                    now,
                ),
                scored_entry(
                    "user_msg_1",
                    "golf raw autosave",
                    MemoryCategory::Conversation,
                    Some(0.99),
                    None,
                    now,
                ),
            ]
        }

        fn cfg(strategy: rerank::RerankStrategy, endpoint: Option<String>) -> MemoryInjectConfig {
            MemoryInjectConfig {
                limit: 2,
                min_relevance_score: 0.3,
                rerank_enabled: true,
                candidate_multiplier: 4,
                rerank: rerank::RerankConfig {
                    strategy,
                    threshold: 2,
                    importance_weight: 0.2,
                    recency_weight: 0.1,
                    min_relevance_score: 0.3,
                    final_limit: 2,
                    candidate_pool_cap: 8,
                },
                external_rerank: endpoint.map(|endpoint| zeroclaw_memory::ExternalRerankSettings {
                    endpoint,
                    model: String::new(),
                    timeout: std::time::Duration::from_secs(5),
                    max_candidates: 16,
                    allow_private_endpoint: true,
                    nat64_prefixes: Ok(Vec::new()),
                    min_score: None,
                    api_key: None,
                    tls_ca_cert_path: None,
                }),
                ..Default::default()
            }
        }

        async fn render(cfg: &MemoryInjectConfig) -> String {
            let mem = FixtureMemory::with(pool(chrono::Utc::now()));
            render_memory_context(
                &mem,
                &RecordingObserver::default(),
                "which supplier sent the invoice",
                &[],
                cfg,
                true,
                meta(),
            )
            .await
        }

        /// The block the `none` strategy renders for the same pool: what every
        /// failure must reproduce exactly.
        async fn local_block() -> String {
            render(&cfg(rerank::RerankStrategy::None, None)).await
        }

        fn reply(order: &[(usize, f64)]) -> serde_json::Value {
            serde_json::json!({
                "results": order
                    .iter()
                    .map(|(index, score)| serde_json::json!({"index": index, "relevance_score": score}))
                    .collect::<Vec<_>>()
            })
        }

        async fn server_answering(template: ResponseTemplate) -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/rerank"))
                .respond_with(template)
                .mount(&server)
                .await;
            server
        }

        fn sent_documents(server_requests: &[wiremock::Request]) -> Vec<String> {
            assert_eq!(server_requests.len(), 1, "one rerank call per render");
            let body: serde_json::Value =
                serde_json::from_slice(&server_requests[0].body).expect("json request");
            body["documents"]
                .as_array()
                .expect("documents array")
                .iter()
                .map(|doc| doc.as_str().unwrap().to_string())
                .collect()
        }

        #[tokio::test]
        async fn the_endpoint_order_decides_the_selection() {
            let server = server_answering(ResponseTemplate::new(200).set_body_json(reply(&[
                (3, 0.9),
                (2, 0.7),
                (0, 0.2),
                (1, 0.1),
            ])))
            .await;
            let context = render(&cfg(rerank::RerankStrategy::External, Some(server.uri()))).await;

            let d = context
                .find("] d: ")
                .expect("endpoint's first pick renders");
            let c = context
                .find("] c: ")
                .expect("endpoint's second pick renders");
            assert!(d < c, "{context}");
            assert!(
                !context.contains("] a: ") && !context.contains("] b: "),
                "{context}"
            );
            assert_ne!(context, local_block().await);
        }

        #[tokio::test]
        async fn only_eligible_candidates_above_the_floor_are_sent() {
            let server = server_answering(
                ResponseTemplate::new(200).set_body_json(reply(&[(0, 0.9), (1, 0.8)])),
            )
            .await;
            render(&cfg(rerank::RerankStrategy::External, Some(server.uri()))).await;

            let requests = server.received_requests().await.expect("recorded");
            let documents = sent_documents(&requests);
            assert_eq!(
                documents,
                vec![
                    "alpha project budget",
                    "bravo supplier invoice",
                    "charlie travel booking",
                    "delta webinar speakers",
                ]
            );
            let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(body["query"], "which supplier sent the invoice");
            assert_eq!(body["top_n"], 4);
            assert!(body.get("model").is_none(), "an empty model is omitted");
        }

        #[tokio::test]
        async fn max_candidates_bounds_what_is_sent() {
            let server = server_answering(
                ResponseTemplate::new(200).set_body_json(reply(&[(1, 0.9), (0, 0.8)])),
            )
            .await;
            let mut config = cfg(rerank::RerankStrategy::External, Some(server.uri()));
            if let Some(external) = config.external_rerank.as_mut() {
                external.max_candidates = 2;
            }
            let context = render(&config).await;

            let requests = server.received_requests().await.expect("recorded");
            assert_eq!(
                sent_documents(&requests),
                vec!["alpha project budget", "bravo supplier invoice"]
            );
            let b = context.find("] b: ").expect("reordered head renders");
            let a = context.find("] a: ").expect("reordered head renders");
            assert!(b < a, "{context}");
        }

        #[tokio::test]
        async fn every_failure_renders_the_local_block() {
            let local = local_block().await;
            let failures = [
                (
                    "timeout",
                    ResponseTemplate::new(200)
                        .set_body_json(reply(&[(3, 0.9)]))
                        .set_delay(std::time::Duration::from_millis(1_500)),
                ),
                ("server error", ResponseTemplate::new(500)),
                (
                    "malformed body",
                    ResponseTemplate::new(200).set_body_string("not json"),
                ),
                (
                    "wrong shape",
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})),
                ),
                (
                    "out-of-range index",
                    ResponseTemplate::new(200).set_body_json(reply(&[(3, 0.9), (9, 0.8)])),
                ),
                (
                    "duplicate index",
                    ResponseTemplate::new(200).set_body_json(reply(&[(3, 0.9), (3, 0.8)])),
                ),
            ];
            for (name, template) in failures {
                let server = server_answering(template).await;
                let mut config = cfg(rerank::RerankStrategy::External, Some(server.uri()));
                if name == "timeout" {
                    config.external_rerank.as_mut().unwrap().timeout =
                        std::time::Duration::from_millis(100);
                }
                let context = render(&config).await;
                assert_eq!(context, local, "{name}");
            }

            // Transport: nothing listens on the address.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            let context = render(&cfg(rerank::RerankStrategy::External, Some(closed))).await;
            assert_eq!(context, local, "transport error");
        }

        fn with_floor(endpoint: String, min_score: f64) -> MemoryInjectConfig {
            let mut config = cfg(rerank::RerankStrategy::External, Some(endpoint));
            if let Some(external) = config.external_rerank.as_mut() {
                external.min_score = Some(min_score);
            }
            config
        }

        #[tokio::test]
        async fn the_score_floor_keeps_only_candidates_scored_at_or_above_it() {
            let server = server_answering(ResponseTemplate::new(200).set_body_json(reply(&[
                (3, -1.0),
                (2, -4.0),
                (0, -4.5),
                (1, -9.0),
            ])))
            .await;
            let context = render(&with_floor(server.uri(), -4.0)).await;

            assert!(context.contains("] d: "), "{context}");
            assert!(
                context.contains("] c: "),
                "a score equal to the floor passes: {context}"
            );
            assert!(
                !context.contains("] a: ") && !context.contains("] b: "),
                "{context}"
            );
        }

        #[tokio::test]
        async fn with_a_score_floor_nothing_passing_renders_nothing() {
            let server = server_answering(
                ResponseTemplate::new(200).set_body_json(reply(&[(0, -5.0), (1, -6.0)])),
            )
            .await;
            assert_eq!(render(&with_floor(server.uri(), -4.0)).await, "");
        }

        #[tokio::test]
        async fn with_a_score_floor_every_failure_renders_nothing() {
            for (name, template) in [
                ("server error", ResponseTemplate::new(500)),
                (
                    "malformed body",
                    ResponseTemplate::new(200).set_body_string("not json"),
                ),
            ] {
                let server = server_answering(template).await;
                assert_eq!(render(&with_floor(server.uri(), -4.0)).await, "", "{name}");
            }

            // Transport: nothing listens on the address.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            assert_eq!(
                render(&with_floor(closed, -4.0)).await,
                "",
                "transport error"
            );
        }

        #[tokio::test]
        async fn with_a_score_floor_the_endpoint_is_asked_below_the_threshold() {
            let server =
                server_answering(ResponseTemplate::new(200).set_body_json(reply(&[(1, 2.0)])))
                    .await;
            let mut config = with_floor(server.uri(), -4.0);
            // Without a floor a pool this small skips the endpoint.
            config.rerank.threshold = 50;
            let context = render(&config).await;

            let requests = server.received_requests().await.expect("recorded");
            assert_eq!(
                requests.len(),
                1,
                "the floor needs a score for every candidate"
            );
            assert!(context.contains("] b: "), "{context}");
            assert!(
                !context.contains("] a: "),
                "an unscored candidate cannot pass: {context}"
            );
        }

        #[tokio::test]
        async fn the_external_strategy_without_an_endpoint_renders_the_local_block() {
            let context = render(&cfg(rerank::RerankStrategy::External, None)).await;
            assert_eq!(context, local_block().await);
        }

        #[test]
        fn from_memory_config_builds_endpoint_settings_only_for_the_external_stage() {
            let mut memory = zeroclaw_config::schema::MemoryConfig::default();
            memory.external_rerank.endpoint = " http://127.0.0.1:8098 ".into();
            memory.external_rerank.timeout_ms = 900;
            memory.external_rerank.max_candidates = 12;
            memory.external_rerank.allow_private_endpoint = true;
            memory.external_rerank.min_score = Some(-4.0);

            memory.rerank_strategy = "external".into();
            let off = MemoryInjectConfig::from_memory_config(&memory, 5, &[]);
            assert!(off.external_rerank.is_none(), "stage off sends nothing");

            memory.rerank_enabled = true;
            let on = MemoryInjectConfig::from_memory_config(&memory, 5, &[]);
            assert_eq!(on.rerank.strategy, rerank::RerankStrategy::External);
            let external = on.external_rerank.expect("settings for the external stage");
            assert_eq!(external.endpoint, "http://127.0.0.1:8098");
            assert_eq!(external.timeout, std::time::Duration::from_millis(900));
            assert_eq!(external.max_candidates, 12);
            assert!(external.allow_private_endpoint);
            assert_eq!(external.min_score, Some(-4.0));
            assert_eq!(external.api_key, None);
            assert_eq!(external.tls_ca_cert_path, None);

            // The key and CA path reach the client, trimmed; blank means unset.
            let resolve = |memory: &zeroclaw_config::schema::MemoryConfig| {
                MemoryInjectConfig::from_memory_config(memory, 5, &[])
                    .external_rerank
                    .expect("settings for the external stage")
            };
            let mut secured = memory.clone();
            secured.external_rerank.api_key = Some(" sk-test-not-a-real-key\n".into());
            secured.external_rerank.tls_ca_cert_path = Some(" /etc/zeroclaw/ca.pem ".into());
            let resolved = resolve(&secured);
            assert_eq!(
                resolved.api_key,
                zeroclaw_memory::RerankApiKey::new("sk-test-not-a-real-key")
            );
            assert_eq!(
                resolved.tls_ca_cert_path,
                Some(std::path::PathBuf::from("/etc/zeroclaw/ca.pem"))
            );
            secured.external_rerank.api_key = Some("  ".into());
            secured.external_rerank.tls_ca_cert_path = Some("  ".into());
            let blank = resolve(&secured);
            assert_eq!(blank.api_key, None);
            assert_eq!(blank.tls_ca_cert_path, None);

            // The deployment's NAT64 prefixes reach the endpoint guard; a list
            // that does not parse is kept as invalid, which refuses every call.
            let prefixes = vec!["2001:67c:2b0:db32:0:1::/96".to_string()];
            let with_prefixes = MemoryInjectConfig::from_memory_config(&memory, 5, &prefixes)
                .external_rerank
                .expect("settings for the external stage");
            assert_eq!(
                with_prefixes.nat64_prefixes,
                zeroclaw_memory::ExternalRerankSettings::parse_nat64_prefixes(&prefixes)
            );
            assert_eq!(
                with_prefixes.nat64_prefixes.map(|parsed| parsed.len()),
                Ok(1)
            );
            let malformed =
                MemoryInjectConfig::from_memory_config(&memory, 5, &["not-a-prefix".to_string()])
                    .external_rerank
                    .expect("settings for the external stage");
            assert!(malformed.nat64_prefixes.is_err());

            memory.rerank_strategy = "mmr".into();
            let mmr = MemoryInjectConfig::from_memory_config(&memory, 5, &[]);
            assert!(
                mmr.external_rerank.is_none(),
                "another strategy sends nothing"
            );
        }
    }
}

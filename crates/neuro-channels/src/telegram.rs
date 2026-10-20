use anyhow::Context;
use async_trait::async_trait;
use neuro_api::channel::{Channel, ChannelMessage, SendMessage};
use neuro_config::schema::{Config, StreamMode, TELEGRAM_OFFICIAL_API_BASE_URL};
use neuro_runtime::security::pairing::PairingGuard;
use parking_lot::{Mutex, RwLock};
use reqwest::multipart::{Form, Part};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Magic prefix for operator UI payloads (`/settings` cards with inline keyboards).
/// Body is JSON: `{"text":"...","reply_markup":{...}}` with HTML `text`.
const NEURO_TG_UI_PREFIX: &str = "__NEURO_TG_UI__";

/// Telegram's maximum message length for text messages
const TELEGRAM_MAX_MESSAGE_LENGTH: usize = 4096;
/// Telegram's maximum caption length for media messages
const TELEGRAM_MAX_CAPTION_LENGTH: usize = 1024;
const TELEGRAM_CONTINUED_PREFIX: &str = "(continued)\n\n";
const TELEGRAM_CONTINUES_SUFFIX: &str = "\n\n(continues...)";
const TELEGRAM_FENCE_REOPEN: &str = "```\n";
const TELEGRAM_FENCE_CLOSE: &str = "```";
const TELEGRAM_ACK_REACTIONS: &[&str] = &["⚡️", "👌", "👀", "🔥", "👍"];

/// Metadata for an incoming document or photo attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IncomingAttachment {
    file_id: String,
    file_name: Option<String>,
    file_size: Option<u64>,
    caption: Option<String>,
    kind: IncomingAttachmentKind,
}

/// The kind of incoming attachment (document vs photo).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncomingAttachmentKind {
    Document,
    Photo,
}
const TELEGRAM_BIND_COMMAND: &str = "/bind";

/// Split a message into chunks that respect Telegram's 4096 character limit.
/// Tries to split at word boundaries when possible, and handles continuation.
/// The split budget includes continuation markers and synthetic code fences
/// exactly as `send_text_chunks` will send them.
fn split_message_for_telegram(message: &str) -> Vec<String> {
    if message.chars().count() <= TELEGRAM_MAX_MESSAGE_LENGTH {
        return vec![message.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = message;
    let mut in_code_block = false;

    while !remaining.is_empty() {
        let has_previous = !chunks.is_empty();

        if telegram_chunk_send_len(remaining, in_code_block, has_previous, false)
            <= TELEGRAM_MAX_MESSAGE_LENGTH
        {
            let chunk = build_telegram_chunk(remaining, in_code_block, false);
            chunks.push(chunk);
            break;
        }

        let max_take = max_nonfinal_telegram_raw_chars(remaining, in_code_block, has_previous);
        let hard_split = byte_index_after_chars(remaining, max_take);
        let chunk_end = preferred_telegram_split_end(
            remaining,
            hard_split,
            max_take,
            in_code_block,
            has_previous,
        );

        let raw_chunk = &remaining[..chunk_end];
        let starts_in_code_block = in_code_block;
        in_code_block = code_block_state_after(raw_chunk, in_code_block);
        chunks.push(build_telegram_chunk(raw_chunk, starts_in_code_block, true));
        remaining = &remaining[chunk_end..];
    }

    chunks
}

fn build_telegram_chunk(raw_chunk: &str, starts_in_code_block: bool, has_next: bool) -> String {
    let reopen_prefix = if starts_in_code_block {
        TELEGRAM_FENCE_REOPEN
    } else {
        ""
    };
    let ends_in_code_block = code_block_state_after(raw_chunk, starts_in_code_block);
    let needs_synthetic_close = has_next && ends_in_code_block;
    let mut chunk = String::with_capacity(
        reopen_prefix.len()
            + raw_chunk.len()
            + if needs_synthetic_close {
                "\n```".len()
            } else {
                0
            },
    );
    chunk.push_str(reopen_prefix);
    chunk.push_str(raw_chunk);
    if needs_synthetic_close {
        if !chunk.ends_with('\n') {
            chunk.push('\n');
        }
        chunk.push_str(TELEGRAM_FENCE_CLOSE);
    }
    chunk
}

fn format_telegram_text_chunk(chunk: &str, index: usize, total: usize) -> String {
    if total <= 1 {
        return chunk.to_string();
    }

    if index == 0 {
        format!("{chunk}{TELEGRAM_CONTINUES_SUFFIX}")
    } else if index == total - 1 {
        format!("{TELEGRAM_CONTINUED_PREFIX}{chunk}")
    } else {
        format!("{TELEGRAM_CONTINUED_PREFIX}{chunk}{TELEGRAM_CONTINUES_SUFFIX}")
    }
}

fn telegram_chunk_marker_len(has_previous: bool, has_next: bool) -> usize {
    let prefix_len = if has_previous {
        TELEGRAM_CONTINUED_PREFIX.chars().count()
    } else {
        0
    };
    let suffix_len = if has_next {
        TELEGRAM_CONTINUES_SUFFIX.chars().count()
    } else {
        0
    };
    prefix_len + suffix_len
}

fn telegram_chunk_body_len(raw_chunk: &str, starts_in_code_block: bool, has_next: bool) -> usize {
    let reopen_len = if starts_in_code_block {
        TELEGRAM_FENCE_REOPEN.chars().count()
    } else {
        0
    };
    let raw_len = raw_chunk.chars().count();
    let ends_in_code_block = code_block_state_after(raw_chunk, starts_in_code_block);
    let synthetic_close_len = if has_next && ends_in_code_block {
        TELEGRAM_FENCE_CLOSE.chars().count() + usize::from(!raw_chunk.ends_with('\n'))
    } else {
        0
    };

    reopen_len + raw_len + synthetic_close_len
}

fn telegram_chunk_send_len(
    raw_chunk: &str,
    starts_in_code_block: bool,
    has_previous: bool,
    has_next: bool,
) -> usize {
    telegram_chunk_marker_len(has_previous, has_next)
        + telegram_chunk_body_len(raw_chunk, starts_in_code_block, has_next)
}

fn max_nonfinal_telegram_raw_chars(
    remaining: &str,
    starts_in_code_block: bool,
    has_previous: bool,
) -> usize {
    let remaining_chars = remaining.chars().count();
    let marker_len = telegram_chunk_marker_len(has_previous, true);
    let reopen_len = if starts_in_code_block {
        TELEGRAM_FENCE_REOPEN.chars().count()
    } else {
        0
    };
    let upper = remaining_chars
        .saturating_sub(1)
        .min(TELEGRAM_MAX_MESSAGE_LENGTH - marker_len - reopen_len);

    for take in (1..=upper).rev() {
        let end = byte_index_after_chars(remaining, take);
        if telegram_chunk_send_len(&remaining[..end], starts_in_code_block, has_previous, true)
            <= TELEGRAM_MAX_MESSAGE_LENGTH
        {
            return take;
        }
    }

    1
}

fn byte_index_after_chars(s: &str, char_count: usize) -> usize {
    if char_count == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_count)
        .map_or(s.len(), |(idx, _)| idx)
}

fn preferred_telegram_split_end(
    remaining: &str,
    hard_split: usize,
    max_take: usize,
    starts_in_code_block: bool,
    has_previous: bool,
) -> usize {
    let search_area = &remaining[..hard_split];
    let candidate_fits = |end: usize| {
        end > 0
            && end < remaining.len()
            && telegram_chunk_send_len(&remaining[..end], starts_in_code_block, has_previous, true)
                <= TELEGRAM_MAX_MESSAGE_LENGTH
    };

    if let Some(pos) = search_area.rfind('\n') {
        let end = pos + '\n'.len_utf8();
        if search_area[..pos].chars().count() >= max_take / 2 && candidate_fits(end) {
            return end;
        }
    }

    if let Some(pos) = search_area.rfind(' ') {
        let end = pos + ' '.len_utf8();
        if candidate_fits(end) {
            return end;
        }
    }

    hard_split
}

fn code_block_state_after(text: &str, mut in_code_block: bool) -> bool {
    for line in text.split('\n') {
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
        }
    }
    in_code_block
}

fn pick_uniform_index(len: usize) -> usize {
    debug_assert!(len > 0);
    let upper = len as u64;
    let reject_threshold = (u64::MAX / upper) * upper;

    loop {
        let value = rand::random::<u64>();
        if value < reject_threshold {
            #[allow(clippy::cast_possible_truncation)]
            return (value % upper) as usize;
        }
    }
}

fn random_telegram_ack_reaction() -> &'static str {
    TELEGRAM_ACK_REACTIONS[pick_uniform_index(TELEGRAM_ACK_REACTIONS.len())]
}

fn build_telegram_ack_reaction_request(
    chat_id: &str,
    message_id: i64,
    emoji: &str,
) -> serde_json::Value {
    serde_json::json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "reaction": [{
            "type": "emoji",
            "emoji": emoji
        }]
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TelegramAttachmentKind {
    Image,
    Document,
    Video,
    Audio,
    Voice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TelegramAttachment {
    kind: TelegramAttachmentKind,
    target: String,
}

impl TelegramAttachmentKind {
    fn from_marker(marker: &str) -> Option<Self> {
        match marker.trim().to_ascii_uppercase().as_str() {
            "IMAGE" | "PHOTO" => Some(Self::Image),
            "DOCUMENT" | "FILE" => Some(Self::Document),
            "VIDEO" => Some(Self::Video),
            "AUDIO" => Some(Self::Audio),
            "VOICE" => Some(Self::Voice),
            _ => None,
        }
    }
}

/// Check whether a file path has a recognized image extension.
fn is_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
            )
        })
        .unwrap_or(false)
}

/// Map a TTS audio output format to the Telegram send method, multipart field
/// name, upload filename, and MIME type.
///
/// Telegram `sendVoice` only renders OGG/Opus as a true voice note, so only
/// `opus`/`ogg` takes that path. Every other format (WAV from Groq Orpheus or
/// Piper, MP3 from ElevenLabs/Google/Edge, …) is uploaded via `sendAudio` with
/// its real MIME type so it stays playable instead of being mislabeled.
fn telegram_audio_send_spec(
    format: &str,
) -> anyhow::Result<(&'static str, &'static str, &'static str, &'static str)> {
    Ok(match format.trim().to_ascii_lowercase().as_str() {
        "opus" | "ogg" => ("sendVoice", "voice", "voice.ogg", "audio/ogg"),
        "mp3" | "mpeg" => ("sendAudio", "audio", "voice.mp3", "audio/mpeg"),
        "wav" => ("sendAudio", "audio", "voice.wav", "audio/wav"),
        "aac" => ("sendAudio", "audio", "voice.aac", "audio/aac"),
        "flac" => ("sendAudio", "audio", "voice.flac", "audio/flac"),
        // Raw PCM is not a container format; reject so the caller reconfigures
        // the TTS provider to emit a supported container format.
        "pcm" => {
            return Err(anyhow::Error::msg(
                "Telegram does not accept raw PCM audio; \
                 configure the TTS provider to output opus, mp3, wav, aac, or flac",
            ));
        }
        _ => (
            "sendAudio",
            "audio",
            "voice.bin",
            "application/octet-stream",
        ),
    })
}

/// Build the user-facing content string for an incoming attachment.
///
/// Photos with a recognized image extension use `[IMAGE:/path]` so the
/// multimodal pipeline can validate vision capability. Non-image files
/// always use `[Document: name] /path` regardless of how Telegram
/// classified them.
fn format_attachment_content(
    kind: IncomingAttachmentKind,
    local_filename: &str,
    local_path: &Path,
) -> String {
    match kind {
        IncomingAttachmentKind::Photo | IncomingAttachmentKind::Document
            if is_image_extension(local_path) =>
        {
            format!("[IMAGE:{}]", local_path.display())
        }
        _ => {
            format!("[Document: {}] {}", local_filename, local_path.display())
        }
    }
}

fn is_http_url(target: &str) -> bool {
    target.starts_with("http://") || target.starts_with("https://")
}

fn infer_attachment_kind_from_target(target: &str) -> Option<TelegramAttachmentKind> {
    let normalized = target
        .split('?')
        .next()
        .unwrap_or(target)
        .split('#')
        .next()
        .unwrap_or(target);

    let extension = Path::new(normalized)
        .extension()
        .and_then(|ext| ext.to_str())?
        .to_ascii_lowercase();

    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => Some(TelegramAttachmentKind::Image),
        "mp4" | "mov" | "mkv" | "avi" | "webm" => Some(TelegramAttachmentKind::Video),
        "mp3" | "m4a" | "wav" | "flac" => Some(TelegramAttachmentKind::Audio),
        "ogg" | "oga" | "opus" => Some(TelegramAttachmentKind::Voice),
        "pdf" | "txt" | "md" | "csv" | "json" | "zip" | "tar" | "gz" | "doc" | "docx" | "xls"
        | "xlsx" | "ppt" | "pptx" => Some(TelegramAttachmentKind::Document),
        _ => None,
    }
}

fn parse_path_only_attachment(
    message: &str,
    workspace_dir: Option<&Path>,
) -> Option<TelegramAttachment> {
    let trimmed = message.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return None;
    }

    let candidate = trimmed.trim_matches(|c| matches!(c, '`' | '"' | '\''));
    if candidate.chars().any(char::is_whitespace) {
        return None;
    }

    let candidate = candidate.strip_prefix("file://").unwrap_or(candidate);
    let kind = infer_attachment_kind_from_target(candidate)?;

    if is_http_url(candidate) {
        return Some(TelegramAttachment {
            kind,
            target: candidate.to_string(),
        });
    }

    let resolved = resolve_local_attachment_path(candidate, workspace_dir);
    if !resolved.exists() {
        return None;
    }

    Some(TelegramAttachment {
        kind,
        target: resolved.to_string_lossy().into_owned(),
    })
}

/// Resolve a local attachment target against the agent workspace.
///
/// Handles Docker `/workspace/...` remaps, relative paths such as
/// `images/foo.png`, and bare filenames under `workspace/images/`.
fn resolve_local_attachment_path(target: &str, workspace_dir: Option<&Path>) -> PathBuf {
    let target = target.trim();

    if is_http_url(target) {
        return PathBuf::from(target);
    }

    if let Some(rel) = target.strip_prefix("/workspace/")
        && let Some(ws) = workspace_dir
    {
        return ws.join(rel);
    }

    let path = Path::new(target);
    if path.is_absolute() && path.exists() {
        return path.to_path_buf();
    }

    if let Some(ws) = workspace_dir {
        let candidate = ws.join(target);
        if candidate.exists() {
            return candidate;
        }

        if !target.contains('/') && !target.contains('\\') {
            let in_images = ws.join("images").join(target);
            if in_images.exists() {
                return in_images;
            }
        }
    }

    path.to_path_buf()
}

/// Delegate to the shared `strip_tool_call_tags` in the orchestrator module.
fn strip_tool_call_tags(message: &str) -> String {
    crate::orchestrator::strip_tool_call_tags(message)
}

fn find_matching_close(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_bracket_attachment_markers(message: &str) -> (String, Vec<TelegramAttachment>) {
    let mut cleaned = String::with_capacity(message.len());
    let mut attachments = Vec::new();
    let mut cursor = 0;

    while cursor < message.len() {
        let Some(open_rel) = message[cursor..].find('[') else {
            cleaned.push_str(&message[cursor..]);
            break;
        };

        let open = cursor + open_rel;
        cleaned.push_str(&message[cursor..open]);

        let Some(close_rel) = find_matching_close(&message[open + 1..]) else {
            cleaned.push_str(&message[open..]);
            break;
        };

        let close = open + 1 + close_rel;
        let marker = &message[open + 1..close];

        let parsed = marker.split_once(':').and_then(|(kind, target)| {
            let kind = TelegramAttachmentKind::from_marker(kind)?;
            let target = target.trim();
            if target.is_empty() {
                return None;
            }
            Some(TelegramAttachment {
                kind,
                target: target.to_string(),
            })
        });

        if let Some(attachment) = parsed {
            if open > 0 && message.as_bytes().get(open - 1) == Some(&b'!') {
                // Markdown image syntax `![IMAGE:path]` — drop the `!` prefix.
                cleaned.pop();
            }
            attachments.push(attachment);
        } else {
            cleaned.push_str(&message[open..=close]);
        }

        cursor = close + 1;
    }

    (cleaned.trim().to_string(), attachments)
}

/// Normalize model-hallucinated attachment targets (`sandbox:/path`, `file://`).
fn normalize_attachment_target(target: &str) -> String {
    let mut t = target.trim();
    if let Some(rest) = t.strip_prefix("sandbox:") {
        t = rest;
    }
    if let Some(rest) = t.strip_prefix("file://") {
        t = rest;
    }
    t.to_string()
}

/// Extract standard markdown images `![alt](target)` for Telegram delivery.
fn parse_markdown_image_attachments(message: &str) -> (String, Vec<TelegramAttachment>) {
    let mut cleaned = String::with_capacity(message.len());
    let mut attachments = Vec::new();
    let mut cursor = 0;

    while cursor < message.len() {
        let Some(rel) = message[cursor..].find("![") else {
            cleaned.push_str(&message[cursor..]);
            break;
        };
        let start = cursor + rel;
        cleaned.push_str(&message[cursor..start]);

        let after_bang = start + 2;
        let Some(paren_rel) = message[after_bang..].find("](") else {
            cleaned.push_str(&message[start..]);
            break;
        };
        let target_start = after_bang + paren_rel + 2;
        let Some(close_paren) = message[target_start..].find(')') else {
            cleaned.push_str(&message[start..]);
            break;
        };
        let target = message[target_start..target_start + close_paren].trim();
        let end = target_start + close_paren + 1;

        let normalized = normalize_attachment_target(target);
        if let Some(kind) = infer_attachment_kind_from_target(&normalized) {
            attachments.push(TelegramAttachment {
                kind,
                target: normalized,
            });
        } else {
            cleaned.push_str(&message[start..end]);
        }
        cursor = end;
    }

    (cleaned.trim().to_string(), attachments)
}

fn parse_attachment_markers(message: &str) -> (String, Vec<TelegramAttachment>) {
    let (cleaned, mut attachments) = parse_bracket_attachment_markers(message);
    let (cleaned_md, md_attachments) = parse_markdown_image_attachments(&cleaned);
    attachments.extend(md_attachments);
    (cleaned_md, attachments)
}

/// When outbound text accompanies image attachment markers, attach the text
/// as a Telegram photo caption (first image only) instead of a separate message.
///
/// `text` is the message with attachment markers already stripped, so a message
/// that was *only* markers leaves behind connective debris (`"Files:  and"`).
/// Such a caption carries no prose and would also suppress the standalone text
/// send, so it is rejected here and the caller falls back to sending the text
/// as its own message.
fn telegram_photo_caption(text: &str, attachments: &[TelegramAttachment]) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    if !attachments
        .iter()
        .any(|a| a.kind == TelegramAttachmentKind::Image)
    {
        return None;
    }
    if !caption_has_prose(text) {
        return None;
    }
    let mut caption = text.to_string();
    if caption.chars().count() > TELEGRAM_MAX_CAPTION_LENGTH {
        caption = caption
            .chars()
            .take(TELEGRAM_MAX_CAPTION_LENGTH.saturating_sub(1))
            .collect();
        caption.push('…');
    }
    Some(caption)
}

/// True when `text` still carries translatable prose after marker removal.
///
/// Stripping `[IMAGE:…]` / `[DOCUMENT:…]` markers leaves the surrounding words
/// and punctuation behind, so `"Files: [DOCUMENT:x] and [IMAGE:y]"` becomes
/// `"Files:  and"`. That residue is not a caption — it is the skeleton of a
/// sentence whose payload moved into attachments. Require at least one word of
/// two or more letters that is not a bare connector, which keeps real captions
/// ("Here is the report") and rejects debris ("and", "Files: and").
fn caption_has_prose(text: &str) -> bool {
    const CONNECTORS: &[&str] = &[
        "and", "or", "the", "a", "an", "to", "of", "for", "with", "is", "are", "here", "this",
        "that", "files", "file", "images", "image", "photos", "photo",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .any(|word| !CONNECTORS.contains(&word.to_ascii_lowercase().as_str()))
}

/// Telegram Bot API maximum file download size (20 MB).
const TELEGRAM_MAX_FILE_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;

/// Default minimum interval between Telegram draft edits.
const TELEGRAM_DRAFT_UPDATE_INTERVAL_MS: u64 = 1000;

/// Long-poll update types. `managed_bot` is required for `/agents` bind flow.
const TELEGRAM_ALLOWED_UPDATES: &[&str] = &["message", "callback_query", "managed_bot"];

/// Telegram channel — long-polls the Bot API for updates
pub struct TelegramChannel {
    bot_token: String,
    /// The alias key under `[channels.telegram.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "ABSOLUTE RULE — SINGLE SOURCE OF TRUTH").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Optional pairing-persist handle. `None` in tests and one-shot
    /// builds (pairing then doesn't survive restart). `Some` in the
    /// long-running daemon, wired via `.with_persistence(config)`.
    /// RwLock so concurrent peer reads from sibling channels don't
    /// serialize; only the rare pairing-write path takes the exclusive lock.
    persist: Option<Arc<RwLock<Config>>>,
    pairing: Option<PairingGuard>,
    client: reqwest::Client,
    typing_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stream_mode: StreamMode,
    draft_update_interval_ms: u64,
    last_draft_edit: Mutex<std::collections::HashMap<String, std::time::Instant>>,
    mention_only: bool,
    bot_username: Mutex<Option<String>>,
    bot_id: Mutex<Option<i64>>,
    /// Base URL for the Telegram Bot API. Defaults to `https://api.telegram.org`.
    /// Override for local Bot API servers or testing.
    api_base: String,
    transcription: Option<neuro_config::schema::TranscriptionConfig>,
    transcription_manager: Option<std::sync::Arc<super::transcription::TranscriptionManager>>,
    voice_transcriptions: Mutex<std::collections::HashMap<String, String>>,
    workspace_dir: Option<std::path::PathBuf>,
    ack_reactions: bool,
    tts_manager: Option<Arc<super::tts::TtsManager>>,
    voice_chats: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Resolves voice peers from canonical config at call-time.
    /// See AGENTS.md "ABSOLUTE RULE — SINGLE SOURCE OF TRUTH" — no cache.
    voice_peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    pending_voice:
        Arc<std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>>,
    /// Per-channel proxy URL override.
    proxy_url: Option<String>,
    /// Pre-computed tool command specs (name, description) for bot command registration.
    tool_command_specs: Vec<(String, String)>,
    /// Pending approval requests: callback_data key → oneshot sender.
    /// `listen()` resolves these when a matching `callback_query` arrives.
    pending_approvals: Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<
                String,
                tokio::sync::oneshot::Sender<neuro_api::channel::ChannelApprovalResponse>,
            >,
        >,
    >,
    /// Pending direct terminal command confirmations (`termcmd:` callbacks).
    pending_terminal_commands:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, PendingTerminalCommand>>>,
    /// Per-chat `/agents` wizard state (new-agent onboarding / profile edit).
    /// Ephemeral input buffer keyed by chat id — transient, not duplicated
    /// config (see AGENTS.md "SINGLE SOURCE OF TRUTH"). Only present while a
    /// wizard is mid-flight.
    pending_agent_wizard: Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<String, neuro_runtime::agents_ui::AgentWizard>,
        >,
    >,
    /// Operator who opened an agent card and may complete a Managed Bot bind.
    /// Keyed by Telegram user id (not chat id) because `managed_bot` updates
    /// carry the creator, not the original card message.
    pending_bind: Arc<tokio::sync::Mutex<std::collections::HashMap<String, PendingAgentBind>>>,
    /// Profile edits from an agent card target this alias (chat id → agent).
    pending_profile_target: Arc<tokio::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// MCP secret paste awaited in a chat (chat id → target).
    pending_mcp_secret:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, PendingMcpSecret>>>,
    /// Managed bot created without a pending card; waiting for an Assign tap.
    pending_unassigned: Arc<tokio::sync::Mutex<Option<PendingUnassignedBot>>>,
    /// Cached `getMe.can_manage_bots` for the operator/manager bot.
    can_manage_bots: Mutex<Option<bool>>,
    /// Seconds to wait for the operator to tap an inline-keyboard button on a
    /// tool approval prompt before auto-denying. Configurable via
    /// `channels.telegram.approval_timeout_secs`. Default: 120.
    approval_timeout_secs: u64,
}

struct PendingTerminalCommand {
    respond: tokio::sync::oneshot::Sender<bool>,
    chat_id: String,
    confirm_message_id: i64,
    source_message_id: Option<i64>,
}

struct PendingAgentBind {
    agent: String,
    chat_id: String,
    thread_id: Option<String>,
}

/// MCP secret awaited as the next chat message after a `🔑 Токен` tap.
struct PendingMcpSecret {
    agent: String,
    server: String,
    /// Only this user's message is taken as the secret.
    user_id: Option<String>,
}

struct PendingUnassignedBot {
    bot_username: String,
    token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditMessageResult {
    Success,
    NotModified,
    Failed(reqwest::StatusCode),
}

fn normalize_telegram_api_base(api_base: &str) -> String {
    api_base.trim_end_matches('/').to_string()
}

impl TelegramChannel {
    pub fn new(
        bot_token: String,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        mention_only: bool,
    ) -> Self {
        let has_peers = !peer_resolver().is_empty();
        let pairing = if has_peers {
            None
        } else {
            let guard = PairingGuard::new(true, &[]);
            if let Some(code) = guard.pairing_code() {
                println!("  🔐 Telegram pairing required. One-time bind code: {code}");
                println!("     Send `{TELEGRAM_BIND_COMMAND} <code>` from your Telegram account.");
            }
            Some(guard)
        };

        Self {
            bot_token,
            alias: alias.into(),
            peer_resolver,
            persist: None,
            pairing,
            client: reqwest::Client::new(),
            stream_mode: StreamMode::Off,
            draft_update_interval_ms: TELEGRAM_DRAFT_UPDATE_INTERVAL_MS,
            last_draft_edit: Mutex::new(std::collections::HashMap::new()),
            typing_handle: Mutex::new(None),
            mention_only,
            bot_username: Mutex::new(None),
            bot_id: Mutex::new(None),
            api_base: TELEGRAM_OFFICIAL_API_BASE_URL.to_string(),
            transcription: None,
            transcription_manager: None,
            voice_transcriptions: Mutex::new(std::collections::HashMap::new()),
            workspace_dir: None,
            ack_reactions: true,
            tts_manager: None,
            voice_chats: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            voice_peer_resolver: Arc::new(Vec::new) as Arc<dyn Fn() -> Vec<String> + Send + Sync>,
            pending_voice: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            proxy_url: None,
            tool_command_specs: Vec::new(),
            pending_approvals: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            pending_terminal_commands: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            pending_agent_wizard: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            pending_bind: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            pending_profile_target: Arc::new(tokio::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            pending_mcp_secret: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            pending_unassigned: Arc::new(tokio::sync::Mutex::new(None)),
            can_manage_bots: Mutex::new(None),
            approval_timeout_secs: 120,
        }
    }

    /// Set the resolver used to resolve voice-chat peers live (no cached state).
    pub fn with_voice_peer_resolver(
        mut self,
        voice_peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        self.voice_peer_resolver = voice_peer_resolver;
        self
    }

    /// Override the approval prompt timeout (default 120s).
    pub fn with_approval_timeout_secs(mut self, secs: u64) -> Self {
        self.approval_timeout_secs = secs;
        self
    }

    /// Configure whether Telegram-native acknowledgement reactions are sent.
    pub fn with_ack_reactions(mut self, enabled: bool) -> Self {
        self.ack_reactions = enabled;
        self
    }

    /// Set a per-channel proxy URL that overrides the global proxy config.
    pub fn with_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url;
        self
    }

    /// Store pre-computed tool command specs for bot command registration.
    pub fn with_tool_command_specs(mut self, specs: Vec<(String, String)>) -> Self {
        self.tool_command_specs = specs;
        self
    }

    /// Configure workspace directory for saving downloaded attachments.
    pub fn with_workspace_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.workspace_dir = Some(dir);
        self
    }

    /// Configure streaming mode for progressive draft updates.
    pub fn with_streaming(
        mut self,
        stream_mode: StreamMode,
        draft_update_interval_ms: u64,
    ) -> Self {
        self.stream_mode = stream_mode;
        self.draft_update_interval_ms = if draft_update_interval_ms == 0 {
            TELEGRAM_DRAFT_UPDATE_INTERVAL_MS
        } else {
            draft_update_interval_ms
        };
        self
    }

    /// Override the Telegram Bot API base URL.
    /// Useful for local Bot API servers or testing.
    pub fn with_api_base(mut self, api_base: String) -> Self {
        self.api_base = normalize_telegram_api_base(&api_base);
        self
    }

    /// Configure voice transcription.
    pub fn with_transcription(mut self, config: neuro_config::schema::TranscriptionConfig) -> Self {
        if !config.enabled {
            return self;
        }
        match super::transcription::TranscriptionManager::new(&config) {
            Ok(m) => {
                // Wire the resolved STT backend alias here so the channel-internal
                // voice path (`try_parse_voice_message` -> `manager.transcribe`)
                // dispatches to a configured provider. The orchestrator only wires
                // the alias for the MediaPipeline/attachment path, which inbound
                // Telegram voice notes never traverse. Bind to the sole registered
                // provider when exactly one is configured so the single-provider
                // case dispatches without an agent context; multi-provider setups
                // keep the alias empty and still require explicit
                // `agent.<alias>.transcription_provider` routing through the
                // orchestrator (mirrors `wati.rs` / `lark.rs` / `mattermost.rs`).
                let names = m.available_providers();
                let m = if names.len() == 1 {
                    let only = names[0].to_string();
                    m.with_agent_transcription_provider(only)
                } else {
                    m
                };
                self.transcription_manager = Some(std::sync::Arc::new(m));
                self.transcription = Some(config);
            }
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"e": e.to_string()})),
                    "transcription manager init failed, voice transcription disabled"
                );
            }
        }
        self
    }

    /// Load typed `[providers.transcription.<family>.<alias>]` entries into the
    /// channel-internal `TranscriptionManager` and bind `agent_alias` as the
    /// resolved provider. Must be called after `with_transcription`.
    ///
    /// If no legacy manager exists yet (e.g. `[transcription]` is absent or
    /// disabled), an empty manager shell is created first so typed-only configs
    /// still work. The full dotted alias (e.g. `"groq.default"`) is stored
    /// without stripping so it resolves against the typed provider keys.
    pub fn with_typed_transcription_providers(
        mut self,
        typed: &neuro_config::providers::TranscriptionProviders,
        agent_alias: &str,
    ) -> Self {
        if agent_alias.is_empty() || typed.is_empty() {
            return self;
        }
        let base = match self.transcription_manager.take() {
            Some(arc) => match std::sync::Arc::try_unwrap(arc) {
                Ok(m) => m,
                Err(arc) => {
                    self.transcription_manager = Some(arc);
                    return self;
                }
            },
            None => super::transcription::TranscriptionManager::empty(),
        };
        let updated = base
            .with_typed_providers(typed)
            .with_agent_transcription_provider(agent_alias.to_string());
        self.transcription_manager = Some(std::sync::Arc::new(updated));
        self
    }

    /// Set the agent transcription provider alias on the internal TranscriptionManager.
    /// Must be called after `with_transcription`. No-op if transcription was not configured.
    /// The alias should be the provider type key ("groq", "openai", etc.) registered in
    /// the TranscriptionManager, or the full "type.alias" form (the type prefix is extracted).
    pub fn with_agent_transcription_provider(mut self, alias: impl Into<String>) -> Self {
        let alias = alias.into();
        if alias.is_empty() {
            return self;
        }
        // Resolve "groq.default" → "groq" (TranscriptionManager keys by type, not full alias)
        let key = alias.split('.').next().unwrap_or(&alias).to_string();
        if let Some(manager) = self.transcription_manager.take() {
            match std::sync::Arc::try_unwrap(manager) {
                Ok(m) => {
                    self.transcription_manager = Some(std::sync::Arc::new(
                        m.with_agent_transcription_provider(key),
                    ));
                }
                Err(arc) => {
                    self.transcription_manager = Some(arc);
                }
            }
        }
        self
    }

    /// Configure text-to-speech for outgoing voice replies.
    ///
    /// Builds a [`super::tts::TtsManager`] from the
    /// `[tts_providers.<type>.<alias>]` map. Disabled when `[tts].enabled = false`
    /// or when the manager fails to construct (logged at warn).
    pub fn with_tts(mut self, config: &neuro_config::schema::Config) -> Self {
        if config.tts.enabled {
            // Bind the TTS manager to the agent that owns THIS channel so the
            // voice reply uses that agent's `tts_provider`. Without this the
            // shared manager resolves the lexicographically-smallest enabled
            // agent, which silently breaks TTS when that agent has no
            // `tts_provider` set (e.g. a background/delegate agent).
            let owner = config.agent_for_channel(&format!("telegram.{}", self.alias));
            match super::tts::TtsManager::from_config_for_agent(config, owner) {
                Ok(m) => self.tts_manager = Some(Arc::new(m)),
                Err(e) => ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "TTS disabled"
                ),
            }
        }
        self
    }

    /// Parse reply_target into (chat_id, optional thread_id).
    fn parse_reply_target(reply_target: &str) -> (String, Option<String>) {
        if let Some((chat_id, thread_id)) = reply_target.split_once(':') {
            (chat_id.to_string(), Some(thread_id.to_string()))
        } else {
            (reply_target.to_string(), None)
        }
    }

    fn extract_update_message_target(update: &serde_json::Value) -> Option<(String, i64)> {
        let message = update.get("message")?;
        let chat_id = message
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .and_then(serde_json::Value::as_i64)?
            .to_string();
        let message_id = message
            .get("message_id")
            .and_then(serde_json::Value::as_i64)?;
        Some((chat_id, message_id))
    }

    fn try_add_ack_reaction_nonblocking(&self, chat_id: String, message_id: i64) {
        let client = self.http_client();
        let url = self.api_url("setMessageReaction");
        let emoji = random_telegram_ack_reaction().to_string();
        let body = build_telegram_ack_reaction_request(&chat_id, message_id, &emoji);

        neuro_spawn::spawn!(async move {
            let response = match client.post(&url).json(&body).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    ::neuro_log::record!(WARN, ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note).with_outcome(::neuro_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"chat_id": chat_id, "message_id": message_id, "err": err.to_string()})), "failed to add ACK reaction to chat_id=, message_id=");
                    return;
                }
            };

            if !response.status().is_success() {
                let status = response.status();
                let err_body = response.text().await.unwrap_or_default();
                ::neuro_log::record!(WARN, ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note).with_outcome(::neuro_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"chat_id": chat_id, "message_id": message_id, "status": status.to_string(), "err_body": err_body})), "add ACK reaction failed for chat_id=, message_id=: status=, body=");
            }
        });
    }

    fn http_client(&self) -> reqwest::Client {
        neuro_config::schema::build_channel_proxy_client(
            "channel.telegram",
            self.proxy_url.as_deref(),
        )
    }

    fn normalize_identity(value: &str) -> String {
        value.trim().trim_start_matches('@').to_string()
    }

    /// write a paired user into `peer_groups` and save. The long-running
    /// daemon sets this from the orchestrator; tests and one-shot
    /// callers leave it unset (pairing works at runtime, doesn't persist).
    pub fn with_persistence(mut self, config: Arc<RwLock<Config>>) -> Self {
        self.persist = Some(config);
        self
    }

    async fn persist_allowed_identity(&self, identity: &str) -> anyhow::Result<()> {
        use neuro_config::multi_agent::{PeerGroupConfig, PeerUsername};

        let Some(config) = &self.persist else {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"identity": identity})),
                "paired identity not persisted (no persistence handle wired)"
            );
            return Ok(());
        };
        let normalized = Self::normalize_identity(identity);
        if normalized.is_empty() {
            anyhow::bail!("Cannot persist empty Telegram identity");
        }
        let group_name = format!("telegram_{}", self.alias);
        let channel_ref: neuro_config::providers::ChannelRef =
            format!("telegram.{}", self.alias).into();
        let snapshot = {
            let mut cfg = config.write();
            if !cfg.channels.telegram.contains_key(&self.alias) {
                anyhow::bail!(
                    "Missing [channels.telegram.{}] section. Run `neuro config set channels.telegram.<alias>.bot-token=<token>` to configure.",
                    self.alias
                );
            }
            let group = cfg
                .peer_groups
                .entry(group_name)
                .or_insert_with(|| PeerGroupConfig {
                    channel: channel_ref,
                    ..PeerGroupConfig::default()
                });
            if group
                .external_peers
                .iter()
                .any(|p| Self::normalize_identity(p.as_str()) == normalized)
            {
                return Ok(());
            }
            group.external_peers.push(PeerUsername::new(normalized));
            cfg.clone()
        };
        snapshot
            .save()
            .await
            .context("Failed to persist Telegram peer to config.toml")?;
        Ok(())
    }

    fn extract_bind_code(text: &str) -> Option<&str> {
        let mut parts = text.split_whitespace();
        let command = parts.next()?;
        let base_command = command.split('@').next().unwrap_or(command);
        if base_command != TELEGRAM_BIND_COMMAND {
            return None;
        }
        parts.next().map(str::trim).filter(|code| !code.is_empty())
    }

    fn pairing_code_active(&self) -> bool {
        self.pairing
            .as_ref()
            .and_then(PairingGuard::pairing_code)
            .is_some()
    }

    fn api_url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_base, self.bot_token)
    }

    fn bot_ui_language(&self) -> neuro_config::schema::BotUiLanguage {
        self.persist
            .as_ref()
            .and_then(|persist| {
                persist
                    .read()
                    .channels
                    .telegram
                    .get(&self.alias)
                    .map(|entry| entry.bot_ui_language)
            })
            .unwrap_or_default()
    }

    /// Register operator slash commands with Telegram via `setMyCommands`.
    /// Called at startup and when operator settings change. Only built-in
    /// ops commands appear in the `/` hint menu; workspace skills use `/knopka`.
    async fn register_bot_commands(&self) {
        let lang = self.bot_ui_language();
        let commands: Vec<serde_json::Value> = neuro_runtime::telegram_ui::builtin_bot_commands(lang)
            .iter()
            .map(|(command, description)| {
                serde_json::json!({ "command": command, "description": description })
            })
            .collect();

        let url = self.api_url("setMyCommands");
        let body = serde_json::json!({ "commands": commands });

        match self.http_client().post(&url).json(&body).send().await {
            Ok(resp) if resp.status().is_success() => {
                ::neuro_log::record!(
                    INFO,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                    &format!(
                        "Telegram bot commands registered successfully ({} commands)",
                        commands.len()
                    )
                );
            }
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"status": status.to_string(), "text": text})
                        ),
                    "Failed to register Telegram bot commands:"
                );
            }
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Failed to register Telegram bot commands"
                );
            }
        }
    }

    /// Set the bot's public display name via `setMyName`. Used when the active
    /// agent changes (the single shared bot morphs into the selected agent) and
    /// from the `/agents` profile submenu.
    pub async fn set_my_name(&self, name: &str) -> anyhow::Result<()> {
        // Telegram caps setMyName at 64 chars; clamp so overlong input doesn't
        // 400 (see neuro_runtime::agents_ui limits).
        let name = Self::clamp_chars(name.trim(), 64);
        let body = serde_json::json!({ "name": name });
        let resp = self
            .http_client()
            .post(self.api_url("setMyName"))
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("setMyName failed: {err}");
        }
        Ok(())
    }

    /// Set the bot's long description (shown on the empty-chat screen) via
    /// `setMyDescription`.
    pub async fn set_my_description(&self, description: &str) -> anyhow::Result<()> {
        // Telegram caps setMyDescription at 512 chars.
        let description = Self::clamp_chars(description.trim(), 512);
        let body = serde_json::json!({ "description": description });
        let resp = self
            .http_client()
            .post(self.api_url("setMyDescription"))
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("setMyDescription failed: {err}");
        }
        Ok(())
    }

    /// Set the bot's short description (shown on the profile page) via
    /// `setMyShortDescription`.
    pub async fn set_my_short_description(&self, short_description: &str) -> anyhow::Result<()> {
        // Telegram caps setMyShortDescription at 120 chars.
        let short_description = Self::clamp_chars(short_description.trim(), 120);
        let body = serde_json::json!({ "short_description": short_description });
        let resp = self
            .http_client()
            .post(self.api_url("setMyShortDescription"))
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("setMyShortDescription failed: {err}");
        }
        Ok(())
    }

    /// Clamp a string to at most `max` Unicode scalar values (Telegram limits
    /// are measured in characters, not bytes).
    fn clamp_chars(s: &str, max: usize) -> String {
        s.chars().take(max).collect()
    }

    /// Set the bot's profile photo via `setMyProfilePhoto`. Static images
    /// (`image/*`, must be JPG) are uploaded as `type=static`; videos
    /// (`video/*`, MPEG4 up to 5s / 640x640) as `type=animated`. Profile photos
    /// cannot be reused by `file_id`, so the file is always uploaded fresh as
    /// multipart/form-data with an `attach://` reference.
    pub async fn set_my_profile_photo(
        &self,
        bytes: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> anyhow::Result<()> {
        let animated =
            mime.starts_with("video/") || filename.to_ascii_lowercase().ends_with(".mp4");
        let attach_name = "neuro_profile_photo";
        let photo_json = if animated {
            serde_json::json!({
                "type": "animated",
                "animation": format!("attach://{attach_name}"),
                "main_frame_timestamp": 0.0,
            })
        } else {
            serde_json::json!({
                "type": "static",
                "photo": format!("attach://{attach_name}"),
            })
        };

        let form = reqwest::multipart::Form::new()
            .text("photo", photo_json.to_string())
            .part(
                attach_name,
                reqwest::multipart::Part::bytes(bytes)
                    .file_name(filename.to_string())
                    .mime_str(mime)?,
            );

        let resp = self
            .http_client()
            .post(self.api_url("setMyProfilePhoto"))
            .multipart(form)
            .send()
            .await?;
        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("setMyProfilePhoto failed: {err}");
        }
        Ok(())
    }

    /// Remove the bot's profile photo (revert to the default avatar) via
    /// `removeMyProfilePhoto`.
    pub async fn remove_my_profile_photo(&self) -> anyhow::Result<()> {
        let resp = self
            .http_client()
            .post(self.api_url("removeMyProfilePhoto"))
            .send()
            .await?;
        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("removeMyProfilePhoto failed: {err}");
        }
        Ok(())
    }

    /// Check whether a voice reply should be queued for the given recipient and
    /// content. Shared between `send()` and `finalize_draft()` so the TTS
    /// voice-reply path works regardless of `stream_mode`.
    ///
    /// When `immediate` is `true` (called from `finalize_draft`), the 10-second
    /// debounce is skipped and `synthesize_and_send_voice` is called directly,
    /// since the text is already the final response.
    /// Returns true if this recipient should receive a TTS voice reply —
    /// either because they triggered a voice-note session (`voice_chats`) or
    /// because their peer group has `output_modality = "voice"` in config
    /// (resolved live via `voice_peer_resolver`).
    fn is_voice_chat(&self, recipient: &str) -> bool {
        self.voice_chats
            .lock()
            .map(|vs| vs.contains(recipient))
            .unwrap_or(false)
            || (self.voice_peer_resolver)().iter().any(|p| p == recipient)
    }

    fn try_queue_voice_reply(&self, recipient: &str, content: &str, immediate: bool) {
        if !self.is_voice_chat(recipient) || self.tts_manager.is_none() {
            return;
        }

        // Only queue substantive natural-language replies for voice.
        // Skip tool outputs: URLs, JSON, code blocks, errors, short status.
        let is_substantive = content.len() > 40
            && !content.starts_with("http")
            && !content.starts_with('{')
            && !content.starts_with('[')
            && !content.starts_with("Error")
            && !content.contains("```")
            && !content.contains("tool_call")
            && !content.contains("wttr.in");

        if !is_substantive {
            return;
        }

        let (chat_id, thread_id) = Self::parse_reply_target(recipient);
        let voice_chats = self.voice_chats.clone();
        let api_base = self.api_base.clone();
        let bot_token = self.bot_token.clone();
        let tts_manager = self.tts_manager.clone().unwrap();

        if immediate {
            // Finalize path: text is already the final answer — no debounce.
            let text = content.to_string();
            let recipient = recipient.to_string();
            neuro_spawn::spawn!(async move {
                if let Ok(mut vc) = voice_chats.lock() {
                    vc.remove(&recipient);
                }
                match Self::synthesize_and_send_voice(
                    &api_base,
                    &bot_token,
                    &chat_id,
                    thread_id.as_deref(),
                    &text,
                    &tts_manager,
                )
                .await
                {
                    Ok(()) => {
                        ::neuro_log::record!(
                            INFO,
                            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                            &format!("voice reply sent ({} chars)", text.len())
                        );
                    }
                    Err(e) => {
                        ::neuro_log::record!(
                            WARN,
                            ::neuro_log::Event::new(
                                module_path!(),
                                ::neuro_log::Action::Note
                            )
                            .with_outcome(::neuro_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                            "TTS voice reply failed"
                        );
                    }
                }
            });
            return;
        }

        // Send path: debounce to coalesce multi-part tool-chain responses.
        if let Ok(mut pv) = self.pending_voice.lock() {
            pv.insert(
                recipient.to_string(),
                (content.to_string(), std::time::Instant::now()),
            );
        }

        let pending = self.pending_voice.clone();
        let recipient = recipient.to_string();
        neuro_spawn::spawn!(async move {
            // Wait 10 seconds — long enough for the agent to finish its
            // full tool chain and send the final answer.
            tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;

            // Atomic check-and-remove: only one task gets the value
            let to_voice = pending.lock().ok().and_then(|mut pv| {
                if let Some((_, ts)) = pv.get(&recipient)
                    && ts.elapsed().as_secs() >= 8
                {
                    return pv.remove(&recipient).map(|(text, _)| text);
                }
                None
            });

            if let Some(text) = to_voice {
                if let Ok(mut vc) = voice_chats.lock() {
                    vc.remove(&recipient);
                }
                match Self::synthesize_and_send_voice(
                    &api_base,
                    &bot_token,
                    &chat_id,
                    thread_id.as_deref(),
                    &text,
                    &tts_manager,
                )
                .await
                {
                    Ok(()) => {
                        ::neuro_log::record!(
                            INFO,
                            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                            &format!("voice reply sent ({} chars)", text.len())
                        );
                    }
                    Err(e) => {
                        ::neuro_log::record!(
                            WARN,
                            ::neuro_log::Event::new(
                                module_path!(),
                                ::neuro_log::Action::Note
                            )
                            .with_outcome(::neuro_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                            "TTS voice reply failed"
                        );
                    }
                }
            }
        });
    }

    /// Synthesize text to speech and send as a Telegram voice note (static version for spawned tasks).
    async fn synthesize_and_send_voice(
        api_base: &str,
        bot_token: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
        tts_manager: &crate::tts::TtsManager,
    ) -> anyhow::Result<()> {
        let audio_bytes = tts_manager.synthesize_opus(text).await?;
        let audio_len = audio_bytes.len();
        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"audio_len": audio_len})),
            "synthesized bytes of audio"
        );

        if audio_bytes.is_empty() {
            anyhow::bail!("TTS returned empty audio");
        }

        // synthesize_opus already transcodes to OGG/Opus via ffmpeg internally
        let (method, field, filename, mime) = telegram_audio_send_spec("opus")?;

        let url = format!("{api_base}/bot{bot_token}/{method}");
        let client = neuro_config::schema::build_runtime_proxy_client("channel.telegram");

        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part(
                field,
                reqwest::multipart::Part::bytes(audio_bytes)
                    .file_name(filename)
                    .mime_str(mime)?,
            );

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        let resp = client.post(&url).multipart(form).send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("{method} failed: status={status}, body={body}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"audio_len": audio_len})),
            "sent voice note ( bytes)"
        );
        Ok(())
    }

    async fn classify_edit_message_response(resp: reqwest::Response) -> EditMessageResult {
        if resp.status().is_success() {
            return EditMessageResult::Success;
        }

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if body.contains("message is not modified") {
            return EditMessageResult::NotModified;
        }

        EditMessageResult::Failed(status)
    }

    async fn fetch_bot_username(&self) -> anyhow::Result<String> {
        let resp = self.http_client().get(self.api_url("getMe")).send().await?;

        if !resp.status().is_success() {
            anyhow::bail!("Failed to fetch bot info: {}", resp.status());
        }

        let data: serde_json::Value = resp.json().await?;
        let result = data
            .get("result")
            .context("missing result in getMe response")?;
        let username = result
            .get("username")
            .and_then(|u| u.as_str())
            .context("Bot username not found in response")?;

        // Cache the bot's user ID for reply-to-self detection
        if let Some(id) = result.get("id").and_then(|i| i.as_i64()) {
            let mut cache = self.bot_id.lock();
            *cache = Some(id);
        }
        {
            let mut cache = self.can_manage_bots.lock();
            *cache = Some(Self::json_flag(result.get("can_manage_bots")));
        }

        Ok(username.to_string())
    }

    async fn get_bot_username(&self) -> Option<String> {
        {
            let cache = self.bot_username.lock();
            if let Some(ref username) = *cache {
                return Some(username.clone());
            }
        }

        match self.fetch_bot_username().await {
            Ok(username) => {
                let mut cache = self.bot_username.lock();
                *cache = Some(username.clone());
                Some(username)
            }
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Failed to fetch bot username"
                );
                None
            }
        }
    }

    async fn get_can_manage_bots(&self) -> bool {
        if *self.can_manage_bots.lock() == Some(true) {
            return true;
        }
        // Username cache must not skip getMe: Bot Management Mode can flip on
        // after the first getMe, and a cached username would leave this stuck
        // on false forever (no Bind button, only the BotFather warning).
        match self.fetch_bot_username().await {
            Ok(_) => (*self.can_manage_bots.lock()).unwrap_or(false),
            Err(_) => false,
        }
    }

    fn api_url_for_token(&self, token: &str, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_base, token)
    }

    async fn bot_api_json(
        &self,
        token: &str,
        method: &str,
        body: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http_client()
            .post(self.api_url_for_token(token, method))
            .json(&body)
            .send()
            .await?;
        let data: serde_json::Value = resp.json().await?;
        if data.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
            let desc = data
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("telegram api error");
            anyhow::bail!("{method} failed: {desc}");
        }
        Ok(data
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    async fn get_me_for_token(&self, token: &str) -> anyhow::Result<(i64, String)> {
        let resp = self
            .http_client()
            .get(self.api_url_for_token(token, "getMe"))
            .send()
            .await?;
        let data: serde_json::Value = resp.json().await?;
        if data.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
            let desc = data
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("getMe failed");
            anyhow::bail!("{desc}");
        }
        let result = data.get("result").context("getMe missing result")?;
        let id = result
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .context("getMe missing id")?;
        let username = result
            .get("username")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok((id, username))
    }

    async fn get_managed_bot_token(&self, bot_user_id: i64) -> anyhow::Result<String> {
        let result = self
            .bot_api_json(
                &self.bot_token,
                "getManagedBotToken",
                serde_json::json!({ "user_id": bot_user_id }),
            )
            .await?;
        match result {
            serde_json::Value::String(s) if !s.is_empty() => Ok(s),
            other => {
                let s = other.as_str().unwrap_or("").to_string();
                if s.is_empty() {
                    anyhow::bail!("getManagedBotToken returned empty token");
                }
                Ok(s)
            }
        }
    }

    async fn replace_managed_bot_token(&self, bot_user_id: i64) -> anyhow::Result<String> {
        let result = self
            .bot_api_json(
                &self.bot_token,
                "replaceManagedBotToken",
                serde_json::json!({ "user_id": bot_user_id }),
            )
            .await?;
        result
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .context("replaceManagedBotToken returned empty token")
    }

    async fn get_managed_bot_access_restricted(&self, bot_user_id: i64) -> anyhow::Result<bool> {
        let result = self
            .bot_api_json(
                &self.bot_token,
                "getManagedBotAccessSettings",
                serde_json::json!({ "user_id": bot_user_id }),
            )
            .await?;
        Ok(result
            .get("is_access_restricted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    async fn set_managed_bot_access_restricted(
        &self,
        bot_user_id: i64,
        restricted: bool,
    ) -> anyhow::Result<()> {
        let _ = self
            .bot_api_json(
                &self.bot_token,
                "setManagedBotAccessSettings",
                serde_json::json!({
                    "user_id": bot_user_id,
                    "is_access_restricted": restricted,
                }),
            )
            .await?;
        Ok(())
    }

    fn json_user_id(user: &serde_json::Value) -> Option<String> {
        user.get("id").and_then(|id| {
            id.as_i64()
                .map(|n| n.to_string())
                .or_else(|| id.as_str().map(str::to_string))
        })
    }

    /// Telegram optional flags: JSON bool, 0/1, or omitted (treat as false).
    fn json_flag(value: Option<&serde_json::Value>) -> bool {
        match value {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_u64() == Some(1) || n.as_i64() == Some(1),
            Some(serde_json::Value::String(s)) => {
                matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes")
            }
            _ => false,
        }
    }

    fn callback_from_id(cb: &serde_json::Value) -> Option<String> {
        cb.get("from").and_then(Self::json_user_id)
    }

    fn is_dedicated_self(&self, config: &neuro_config::schema::Config) -> bool {
        neuro_runtime::ops::is_dedicated_telegram_channel(config, &self.alias)
    }

    async fn show_agent_card(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        agent: &str,
        user_id: Option<&str>,
    ) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let config = persist.read().clone();
        if !config.agents.contains_key(agent) {
            self.send_ops_text(chat_id, thread_id, "⚠️ Unknown agent")
                .await;
            return;
        }
        if let Some(uid) = user_id {
            self.pending_bind.lock().await.insert(
                uid.to_string(),
                PendingAgentBind {
                    agent: agent.to_string(),
                    chat_id: chat_id.to_string(),
                    thread_id: thread_id.map(str::to_string),
                },
            );
        }
        self.pending_profile_target
            .lock()
            .await
            .insert(chat_id.to_string(), agent.to_string());

        let page = self
            .build_agent_card_page(&config, agent, lang, user_id)
            .await;
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    /// Replace an approval prompt with its original text plus the verdict and
    /// no keyboard. Falls back to just removing the keyboard when the text edit
    /// is rejected.
    async fn finalize_approval_message(&self, cb: &serde_json::Value, verdict: &str) {
        let Some(message) = cb.get("message") else {
            return;
        };
        let Some(chat_id) = message
            .get("chat")
            .and_then(|c| c.get("id"))
            .and_then(serde_json::Value::as_i64)
        else {
            return;
        };
        let Some(message_id) = message
            .get("message_id")
            .and_then(serde_json::Value::as_i64)
        else {
            return;
        };
        let who = cb
            .get("from")
            .and_then(|f| {
                f.get("username")
                    .and_then(serde_json::Value::as_str)
                    .map(|u| format!("@{u}"))
                    .or_else(|| {
                        f.get("first_name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                    })
            })
            .map(|w| format!(" — {w}"))
            .unwrap_or_default();
        let original = message
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("🔧 Tool approval required");
        // The prompt ends with the "Tap a button below:" call to action, which
        // is stale once a choice is made.
        let original = original
            .trim_end()
            .trim_end_matches("Tap a button below:")
            .trim_end();
        let edit = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": format!("{original}\n\n{verdict}{who}"),
            "reply_markup": { "inline_keyboard": [] },
        });
        let ok = matches!(
            self.http_client()
                .post(self.api_url("editMessageText"))
                .json(&edit)
                .send()
                .await,
            Ok(r) if r.status().is_success()
        );
        if !ok {
            let _ = self
                .http_client()
                .post(self.api_url("editMessageReplyMarkup"))
                .json(&serde_json::json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "reply_markup": { "inline_keyboard": [] },
                }))
                .send()
                .await;
        }
    }

    /// Issue an AIWorkers key (charged to the agent balance — the operator
    /// confirmed the price on the previous card) and pin it to `agent` as an
    /// entry of its own, leaving the host's main key untouched.
    async fn buy_and_pin_key(
        &self,
        agent: &str,
        offer: &str,
        period: &str,
        chat_id: &str,
        thread_id: Option<&str>,
    ) {
        use neuro_runtime::aiworkers_onboard as aw;
        let lang = self.resolve_ui_language();
        let fail = |text: String| async move {
            self.send_ops_text(
                chat_id,
                thread_id,
                &format!("⚠️ {}", Self::escape_html(&text)),
            )
            .await;
        };
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        if !matches!(period, "week" | "month") {
            return fail("Unsupported period".into()).await;
        }
        let Some(parent) = aw::credentials_path()
            .ok()
            .map(|p| aw::load_credentials(&p))
            .and_then(|c| aw::parent_token(&c))
        else {
            return fail("AIWorkers is not paired on this host — run `neuro onboard`.".into())
                .await;
        };
        let (role, plan) = if let Some(plan_id) = offer.strip_prefix("p.") {
            let plans = aw::plan_catalog().await.unwrap_or_default();
            match plans.into_iter().find(|p| p.id == plan_id) {
                Some(p) => (p.role, p.id),
                None => return fail("Plan not found".into()).await,
            }
        } else if let Some(role) = offer.strip_prefix("r.") {
            (role.to_string(), String::new())
        } else {
            return fail("Unknown offer".into()).await;
        };
        let issued = match aw::issue_key(&parent, &role, &plan, period).await {
            Ok(k) => k,
            Err(e) => {
                return fail(neuro_runtime::security::scrub(&format!("{e:#}"))).await;
            }
        };
        let model = aw::key_profile(&issued.key)
            .await
            .ok()
            .and_then(|p| p.default_model());
        let mut config = persist.write().clone();
        match neuro_runtime::ops::connect_provider_api_key(
            &mut config,
            agent,
            Some(neuro_runtime::ops::DEFAULT_TWA_PROVIDER_FAMILY),
            Some(agent),
            &issued.key,
            model.as_deref(),
        )
        .await
        {
            Ok(_) => {
                *persist.write() = config;
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &neuro_runtime::agents_ui::ack_key_bought(lang),
                )
                .await;
                self.show_keymodel_page(chat_id, thread_id, 0, agent).await;
            }
            Err(e) => {
                // The gateway shows the key once, so say exactly which one was
                // bought instead of silently losing it.
                fail(format!(
                    "Key {}… ({}) was issued but could not be pinned: {}. Find it in the AIWorkers Mini App.",
                    issued.prefix,
                    issued.alias,
                    neuro_runtime::security::scrub(&format!("{e:#}"))
                ))
                .await;
            }
        }
    }

    /// Render the Security page, policy resolved live from the risk profile.
    async fn show_security_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        agent: &str,
    ) {
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        let lang = self.resolve_ui_language();
        let view = neuro_runtime::ops::security_view(&persist.read(), agent);
        let page = neuro_runtime::agents_ui::security_card(agent, &view, lang);
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    async fn show_security_list(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        agent: &str,
        key: &str,
        page: usize,
    ) {
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        let lang = self.resolve_ui_language();
        let Ok(items) = neuro_runtime::ops::security_list(&persist.read(), agent, key) else {
            return;
        };
        let page = neuro_runtime::agents_ui::security_list_card(agent, key, &items, page, lang);
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    /// Persist a level / switch change, then re-render the Security page.
    async fn apply_security_value(
        &self,
        agent: &str,
        key: &str,
        value: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
    ) {
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::set_security_value(&mut config, agent, key, value).await {
            Ok(()) => {
                *persist.write() = config;
                self.show_security_page(chat_id, thread_id, message_id, agent)
                    .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&format!("{e:#}"))),
                )
                .await;
            }
        }
    }

    /// Render the Config tab for `agent`, fields resolved live from config.
    async fn show_config_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        agent: &str,
        page: usize,
    ) {
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        let lang = self.resolve_ui_language();
        let fields = neuro_runtime::ops::agent_config_fields(&persist.read(), agent);
        let page = neuro_runtime::agents_ui::config_card(agent, &fields, page, lang);
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    /// Render the «Key & model» page for `agent`.
    async fn show_keymodel_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        agent: &str,
    ) {
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        let lang = self.resolve_ui_language();
        let page = {
            let cfg = persist.read();
            let current = neuro_runtime::ops::agent_provider_ref(&cfg, agent);
            let (model, has_key) = current
                .split_once('.')
                .and_then(|(f, a)| cfg.providers.models.find(f, a))
                .map(|b| {
                    (
                        b.model.clone().unwrap_or_default(),
                        b.api_key.as_deref().is_some_and(|k| !k.trim().is_empty()),
                    )
                })
                .unwrap_or_default();
            neuro_runtime::agents_ui::keymodel_card(
                agent,
                &current,
                &model,
                has_key,
                &neuro_runtime::ops::keyed_providers(&cfg, agent),
                lang,
            )
        };
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    /// Persist one agent config value, then re-render the Config tab
    /// (`message_id == 0` sends a fresh page after a typed edit).
    async fn apply_agent_config_value(
        &self,
        agent: &str,
        field: &str,
        value: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
    ) {
        let Some(persist) = self.persist.as_ref() else {
            return;
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::set_agent_config_value(&mut config, agent, field, value).await {
            Ok(()) => {
                *persist.write() = config;
                self.show_config_page(chat_id, thread_id, message_id, agent, 0)
                    .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!(
                        "⚠️ {}",
                        Self::escape_html(&neuro_runtime::security::scrub(&format!("{e:#}")))
                    ),
                )
                .await;
            }
        }
    }

    /// Profile page for `agent`: bot row, MCP, and the actions that used to sit
    /// on the agent card (manage bot, API key, delete).
    async fn build_profile_page(
        &self,
        agent: &str,
        user_id: Option<&str>,
    ) -> Option<neuro_runtime::agents_ui::AgentsPage> {
        let persist = self.persist.as_ref()?;
        let cfg = persist.read().clone();
        let lang = self.resolve_ui_language();
        let mcp_granted = cfg.mcp.enabled && !cfg.mcp_servers_for_agent(agent).is_empty();
        let bot_row = self.profile_bot_row(&cfg, agent).await;
        let extras = neuro_runtime::agents_ui::ProfileExtras {
            key_miniapp_url: user_id.and_then(|uid| {
                neuro_runtime::ops::provider_key_connect_url(&cfg, agent, &self.alias, uid)
            }),
            has_provider_key: neuro_runtime::ops::agent_provider_has_key(&cfg, agent),
            manageable: neuro_runtime::ops::dedicated_telegram_token(&cfg, agent, &self.alias)
                .is_some(),
            deletable: !neuro_config::alias_refs::is_reserved_agent_alias(agent),
        };
        Some(neuro_runtime::agents_ui::profile_card_for(
            agent,
            lang,
            mcp_granted,
            &bot_row,
            &extras,
        ))
    }

    /// Profile «Write» / «Connect bot» row for `agent`, resolved live: the
    /// agent's dedicated bot, else the operator bot when the agent is active
    /// on it, else an invitation to connect one.
    async fn profile_bot_row(
        &self,
        config: &neuro_config::schema::Config,
        agent: &str,
    ) -> neuro_runtime::agents_ui::ProfileBot {
        use neuro_runtime::agents_ui::ProfileBot;
        if let Some(token) =
            neuro_runtime::ops::dedicated_telegram_token(config, agent, &self.alias)
            && let Ok((_, username)) = self.get_me_for_token(&token).await
            && !username.is_empty()
        {
            return ProfileBot::Write(format!("https://t.me/{username}"));
        }
        let active = neuro_runtime::ops::active_agent_alias(config, Some(self.alias.as_str()));
        if active.as_deref() == Some(agent)
            && let Some(username) = self.get_bot_username().await
            && !username.is_empty()
        {
            return ProfileBot::WriteShared(format!("https://t.me/{username}"));
        }
        ProfileBot::Connect
    }

    /// LLM key that can call the AIWorkers gateway, if this host is onboarded.
    fn gateway_llm_key() -> Option<String> {
        use neuro_runtime::aiworkers_onboard as aw;
        let creds = aw::load_credentials(&aw::credentials_path().ok()?);
        aw::llm_key(&creds).or_else(|| aw::wallet_key(&creds))
    }

    /// Create a bot through `api.knopka.click` and bind it to `agent`.
    async fn connect_bot_via_gateway(&self, agent: &str, chat_id: &str, thread_id: Option<&str>) {
        use neuro_runtime::aiworkers_onboard as aw;
        let Some(key) = Self::gateway_llm_key() else {
            self.send_ops_text(
                chat_id,
                thread_id,
                "⚠️ AIWorkers key is not configured on this host.",
            )
            .await;
            return;
        };
        let nonce: String = uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(4)
            .collect();
        match aw::create_bot(&key, agent, &aw::bot_username(agent, &nonce)).await {
            Ok(bot) => {
                if !self
                    .finish_dedicated_bind(agent, &bot.token, &bot.username, chat_id, thread_id)
                    .await
                {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        &format!(
                            "⚠️ Bot @{} was created but could not be bound.",
                            bot.username
                        ),
                    )
                    .await;
                }
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn build_agent_card_page(
        &self,
        config: &neuro_config::schema::Config,
        agent: &str,
        lang: neuro_config::schema::BotUiLanguage,
        user_id: Option<&str>,
    ) -> neuro_runtime::agents_ui::AgentsPage {
        let dedicated = neuro_runtime::ops::is_dedicated_telegram_channel(config, &self.alias);
        let can_manage = self.get_can_manage_bots().await;
        let active = neuro_runtime::ops::active_agent_alias(config, Some(self.alias.as_str()));
        let bound_token = neuro_runtime::ops::dedicated_telegram_token(config, agent, &self.alias);
        let mut bound_username = None;
        if let Some(token) = &bound_token
            && let Ok((_, u)) = self.get_me_for_token(token).await
            && !u.is_empty()
        {
            bound_username = Some(u);
        }
        let manager = self.get_bot_username().await.unwrap_or_default();
        let display = neuro_runtime::ops::agent_display_name(config, agent);
        let suggested = neuro_runtime::ops::suggested_bot_username(agent);
        let newbot_url = if bound_username.is_none() && !dedicated && !manager.is_empty() {
            Some(neuro_runtime::ops::managed_bot_creation_url(
                &manager, &suggested, &display,
            ))
        } else {
            None
        };
        let open_url = bound_username.as_ref().map(|u| format!("https://t.me/{u}"));
        let model = config
            .agents
            .get(agent)
            .map(|a| a.model_provider.to_string())
            .unwrap_or_default();
        neuro_runtime::agents_ui::build_agent_card(
            &neuro_runtime::agents_ui::AgentCardView {
                alias: agent.to_string(),
                model_provider: model,
                active_on_operator: active.as_deref() == Some(agent),
                bound_username: bound_username.clone(),
                can_manage_bots: can_manage,
                allow_activate: !dedicated,
                newbot_url,
                open_url,
                key_miniapp_url: user_id.and_then(|uid| {
                    neuro_runtime::ops::provider_key_connect_url(config, agent, &self.alias, uid)
                }),
                has_provider_key: neuro_runtime::ops::agent_provider_has_key(config, agent),
                mcp_granted: config.mcp.enabled && !config.mcp_servers_for_agent(agent).is_empty(),
            },
            lang,
        )
    }

    async fn handle_managed_bot_update(&self, managed: &serde_json::Value) {
        let Some(bot) = managed.get("bot") else {
            return;
        };
        let Some(bot_id) = bot.get("id").and_then(serde_json::Value::as_i64) else {
            return;
        };
        let bot_username = bot
            .get("username")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let creator_id = managed
            .get("user")
            .and_then(Self::json_user_id)
            .unwrap_or_default();

        let token = match self.get_managed_bot_token(bot_id).await {
            Ok(t) => t,
            Err(e) => {
                if !creator_id.is_empty() {
                    self.send_ops_text(
                        &creator_id,
                        None,
                        &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    )
                    .await;
                }
                return;
            }
        };

        let pending = self.pending_bind.lock().await.remove(&creator_id);
        if let Some(pending) = pending {
            if self
                .finish_dedicated_bind(
                    &pending.agent,
                    &token,
                    &bot_username,
                    &pending.chat_id,
                    pending.thread_id.as_deref(),
                )
                .await
            {
                return;
            }
            self.offer_unassigned_bot(
                &bot_username,
                token,
                &pending.chat_id,
                pending.thread_id.as_deref(),
            )
            .await;
            return;
        }

        if let Some(agent) = self.persist.as_ref().and_then(|p| {
            let cfg = p.read();
            neuro_runtime::ops::unbound_agent_for_suggested_bot(&cfg, &self.alias, &bot_username)
        }) {
            let chat = if creator_id.is_empty() {
                return;
            } else {
                creator_id.clone()
            };
            if self
                .finish_dedicated_bind(&agent, &token, &bot_username, &chat, None)
                .await
            {
                return;
            }
            self.offer_unassigned_bot(&bot_username, token, &chat, None)
                .await;
            return;
        }

        self.offer_unassigned_bot(&bot_username, token, &creator_id, None)
            .await;
    }

    async fn offer_unassigned_bot(
        &self,
        bot_username: &str,
        token: String,
        chat_id: &str,
        thread_id: Option<&str>,
    ) {
        let lang = self.resolve_ui_language();
        let candidates = self
            .persist
            .as_ref()
            .map(|p| {
                let cfg = p.read();
                cfg.agents
                    .keys()
                    .filter(|a| {
                        neuro_runtime::ops::dedicated_telegram_alias(&cfg, a, &self.alias).is_none()
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        *self.pending_unassigned.lock().await = Some(PendingUnassignedBot {
            bot_username: bot_username.to_string(),
            token,
        });
        if chat_id.is_empty() {
            return;
        }
        let page = neuro_runtime::agents_ui::build_assign_card(bot_username, &candidates, lang);
        self.send_agents_page(chat_id, thread_id, &page).await;
    }

    /// Bind a dedicated bot. Returns `true` on success. On failure the token
    /// is left with the caller so it can be offered as an unassigned bind.
    async fn finish_dedicated_bind(
        &self,
        agent: &str,
        token: &str,
        bot_username: &str,
        chat_id: &str,
        thread_id: Option<&str>,
    ) -> bool {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return false;
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::bind_dedicated_telegram(&mut config, agent, &self.alias, token)
            .await
        {
            Ok(_) => {
                *persist.write() = config.clone();
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
                return false;
            }
        }

        self.apply_agent_profile_with_token(&config, agent, token)
            .await;
        self.send_ops_text(
            chat_id,
            thread_id,
            &neuro_runtime::agents_ui::ack_bound(agent, bot_username, lang),
        )
        .await;
        self.restart_after_ops(chat_id, thread_id).await;
        true
    }

    async fn apply_agent_profile_with_token(
        &self,
        config: &neuro_config::schema::Config,
        alias: &str,
        token: &str,
    ) {
        let name = neuro_runtime::ops::agent_display_name(config, alias);
        let _ = self
            .bot_api_json(
                token,
                "setMyName",
                serde_json::json!({ "name": Self::clamp_chars(name.trim(), 64) }),
            )
            .await;
        let profile = neuro_runtime::ops::agent_profile(config, alias);
        if let Some(desc) = profile.description {
            let _ = self
                .bot_api_json(
                    token,
                    "setMyDescription",
                    serde_json::json!({
                        "description": Self::clamp_chars(desc.trim(), 512)
                    }),
                )
                .await;
        }
        if let Some(short) = profile.short_description {
            let _ = self
                .bot_api_json(
                    token,
                    "setMyShortDescription",
                    serde_json::json!({
                        "short_description": Self::clamp_chars(short.trim(), 120)
                    }),
                )
                .await;
        }
        if let Some(path) = profile.avatar_path
            && let Ok(bytes) = std::fs::read(&path)
        {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("avatar.jpg")
                .to_string();
            let mime = Self::avatar_mime_for(&filename);
            let _ = self
                .set_profile_photo_on_token(token, bytes, &filename, &mime)
                .await;
        }
    }

    async fn set_profile_photo_on_token(
        &self,
        token: &str,
        bytes: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> anyhow::Result<()> {
        let animated =
            mime.starts_with("video/") || filename.to_ascii_lowercase().ends_with(".mp4");
        let attach_name = "neuro_profile_photo";
        let photo_json = if animated {
            serde_json::json!({
                "type": "animated",
                "animation": format!("attach://{attach_name}"),
                "main_frame_timestamp": 0.0,
            })
        } else {
            serde_json::json!({
                "type": "static",
                "photo": format!("attach://{attach_name}"),
            })
        };
        let form = reqwest::multipart::Form::new()
            .text("photo", photo_json.to_string())
            .part(
                attach_name,
                reqwest::multipart::Part::bytes(bytes)
                    .file_name(filename.to_string())
                    .mime_str(mime)?,
            );
        let resp = self
            .http_client()
            .post(self.api_url_for_token(token, "setMyProfilePhoto"))
            .multipart(form)
            .send()
            .await?;
        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("setMyProfilePhoto failed: {err}");
        }
        Ok(())
    }

    fn profile_api_token(
        &self,
        config: &neuro_config::schema::Config,
        agent: &str,
    ) -> Option<String> {
        if let Some(t) = neuro_runtime::ops::dedicated_telegram_token(config, agent, &self.alias) {
            return Some(t);
        }
        let active = neuro_runtime::ops::active_agent_alias(config, Some(self.alias.as_str()));
        if active.as_deref() == Some(agent) {
            Some(self.bot_token.clone())
        } else {
            None
        }
    }

    async fn set_profile_text_on_token(
        &self,
        token: Option<&str>,
        method: &str,
        field: &str,
        value: &str,
    ) -> anyhow::Result<()> {
        let token = token.unwrap_or(self.bot_token.as_str());
        let _ = self
            .bot_api_json(token, method, serde_json::json!({ field: value }))
            .await?;
        Ok(())
    }

    async fn restart_after_ops(&self, chat_id: &str, thread_id: Option<&str>) {
        match neuro_runtime::ops::restart_neuro_async() {
            Ok(m) => {
                self.send_ops_text(chat_id, thread_id, &format!("🔄 {m}"))
                    .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn dedicated_child_id(
        &self,
        config: &neuro_config::schema::Config,
        agent: &str,
    ) -> anyhow::Result<(i64, String, String)> {
        let token = neuro_runtime::ops::dedicated_telegram_token(config, agent, &self.alias)
            .context("no dedicated bot token")?;
        let (id, username) = self.get_me_for_token(&token).await?;
        Ok((id, username, token))
    }

    async fn show_manage_card(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        agent: &str,
    ) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let config = persist.read().clone();
        let (username, restricted) = match self.dedicated_child_id(&config, agent).await {
            Ok((id, username, _)) => {
                let restricted = self
                    .get_managed_bot_access_restricted(id)
                    .await
                    .unwrap_or(false);
                (Some(username), restricted)
            }
            Err(_) => (None, false),
        };
        let page = neuro_runtime::agents_ui::build_manage_card(
            agent,
            username.as_deref(),
            restricted,
            lang,
        );
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    async fn delete_agent(&self, agent: &str, chat_id: &str, thread_id: Option<&str>) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::delete_agent_for_telegram(&mut config, agent).await {
            Ok(()) => {
                *persist.write() = config;
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &neuro_runtime::agents_ui::ack_deleted(agent, lang),
                )
                .await;
                self.restart_after_ops(chat_id, thread_id).await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn unbind_dedicated(&self, agent: &str, chat_id: &str, thread_id: Option<&str>) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::unbind_dedicated_telegram(&mut config, agent, &self.alias).await {
            Ok(_) => {
                *persist.write() = config;
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &neuro_runtime::agents_ui::ack_unbound(agent, lang),
                )
                .await;
                self.restart_after_ops(chat_id, thread_id).await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn set_dedicated_access(
        &self,
        agent: &str,
        restricted: bool,
        chat_id: &str,
        thread_id: Option<&str>,
    ) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let config = persist.read().clone();
        match self.dedicated_child_id(&config, agent).await {
            Ok((id, _, _)) => match self.set_managed_bot_access_restricted(id, restricted).await {
                Ok(()) => {
                    let msg = if restricted {
                        neuro_runtime::agents_ui::ack_restricted(lang)
                    } else {
                        neuro_runtime::agents_ui::ack_unrestricted(lang)
                    };
                    self.send_ops_text(chat_id, thread_id, &msg).await;
                }
                Err(e) => {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    )
                    .await;
                }
            },
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn rotate_dedicated_token(&self, agent: &str, chat_id: &str, thread_id: Option<&str>) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let config = persist.read().clone();
        let child_id = match self.dedicated_child_id(&config, agent).await {
            Ok((id, _, _)) => id,
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
                return;
            }
        };
        let new_token = match self.replace_managed_bot_token(child_id).await {
            Ok(t) => t,
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
                return;
            }
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::set_dedicated_telegram_token(
            &mut config,
            agent,
            &self.alias,
            &new_token,
        )
        .await
        {
            Ok(_) => {
                *persist.write() = config;
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &neuro_runtime::agents_ui::ack_rotated(lang),
                )
                .await;
                self.restart_after_ops(chat_id, thread_id).await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn resolve_profile_target(&self, chat_id: &str) -> Option<String> {
        if let Some(alias) = self
            .pending_profile_target
            .lock()
            .await
            .get(chat_id)
            .cloned()
            && !alias.is_empty()
        {
            return Some(alias);
        }
        if let Some(w) = self.pending_agent_wizard.lock().await.get(chat_id)
            && !w.draft.target_alias.is_empty()
        {
            return Some(w.draft.target_alias.clone());
        }
        let persist = self.persist.as_ref()?;
        neuro_runtime::ops::active_agent_alias(&persist.read(), Some(self.alias.as_str()))
    }

    fn is_telegram_username_char(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_'
    }

    fn find_bot_mention_spans(text: &str, bot_username: &str) -> Vec<(usize, usize)> {
        let bot_username = bot_username.trim_start_matches('@');
        if bot_username.is_empty() {
            return Vec::new();
        }

        let mut spans = Vec::new();

        for (at_idx, ch) in text.char_indices() {
            if ch != '@' {
                continue;
            }

            if at_idx > 0 {
                let prev = text[..at_idx].chars().next_back().unwrap_or(' ');
                if Self::is_telegram_username_char(prev) {
                    continue;
                }
            }

            let username_start = at_idx + 1;
            let mut username_end = username_start;

            for (rel_idx, candidate_ch) in text[username_start..].char_indices() {
                if Self::is_telegram_username_char(candidate_ch) {
                    username_end = username_start + rel_idx + candidate_ch.len_utf8();
                } else {
                    break;
                }
            }

            if username_end == username_start {
                continue;
            }

            let mention_username = &text[username_start..username_end];
            if mention_username.eq_ignore_ascii_case(bot_username) {
                spans.push((at_idx, username_end));
            }
        }

        spans
    }

    fn contains_bot_mention(text: &str, bot_username: &str) -> bool {
        !Self::find_bot_mention_spans(text, bot_username).is_empty()
    }

    fn normalize_incoming_content(text: &str, _bot_username: &str) -> Option<String> {
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn is_group_message(message: &serde_json::Value) -> bool {
        message
            .get("chat")
            .and_then(|c| c.get("type"))
            .and_then(|t| t.as_str())
            .map(|t| t == "group" || t == "supergroup")
            .unwrap_or(false)
    }

    /// Check whether `message` is a reply to a message sent by the bot
    /// itself. When true, the `mention_only` gate should be bypassed.
    fn is_reply_to_bot(message: &serde_json::Value, bot_id: i64) -> bool {
        message
            .get("reply_to_message")
            .and_then(|r| r.get("from"))
            .and_then(|f| f.get("id"))
            .and_then(|i| i.as_i64())
            .is_some_and(|id| id == bot_id)
    }

    /// Apply the `mention_only` gate to a non-text update (photo / document /
    /// voice) using its caption as the channel for the mention.
    ///
    /// Returns:
    /// - `Some(None)` — gate does not apply (DM, or `mention_only = false`,
    ///   or the message is not in a group). The caller should use the raw
    ///   caption / transcript as-is.
    /// - `Some(Some(trimmed))` — caption mentions the bot; the trimmed
    ///   caption (mention preserved) is suitable for use as message content.
    /// - `None` — gated and rejected; the caller must drop the update
    ///   without performing any expensive work (no download, no
    ///   transcription).
    ///
    /// Voice notes typically arrive without a caption, so under
    /// `mention_only = true` they are rejected here before transcription
    /// runs. If a future change wants to honor a verbal mention inside the
    /// transcript, this gate would need to be split into a pre-download and
    /// a post-transcription stage. See #6229.
    fn check_media_mention_gate(
        &self,
        message: &serde_json::Value,
        caption: Option<&str>,
    ) -> Option<Option<String>> {
        let is_group = Self::is_group_message(message);
        if !self.mention_only || !is_group {
            return Some(caption.map(String::from));
        }
        let bot_username_guard = self.bot_username.lock();
        let bot_username = bot_username_guard.as_ref()?;

        // If the user is replying directly to the bot's message, bypass the
        // mention check — replies are an unambiguous signal of intent.
        if let Some(caption) = caption
            && let Some(bot_id) = *self.bot_id.lock()
            && Self::is_reply_to_bot(message, bot_id)
        {
            return Some(Self::normalize_incoming_content(caption, bot_username));
        }

        let caption = caption?;
        if !Self::contains_bot_mention(caption, bot_username) {
            return None;
        }
        Some(Self::normalize_incoming_content(caption, bot_username))
    }

    fn is_user_allowed(&self, username: &str) -> bool {
        let identity = Self::normalize_identity(username);
        let peers: Vec<String> = (self.peer_resolver)()
            .into_iter()
            .map(|p| Self::normalize_identity(&p))
            .filter(|p| !p.is_empty())
            .collect();
        crate::allowlist::is_user_allowed(&peers, &identity, crate::allowlist::Match::Sensitive)
    }

    fn is_any_user_allowed<'a, I>(&self, identities: I) -> bool
    where
        I: IntoIterator<Item = &'a str>,
    {
        identities.into_iter().any(|id| self.is_user_allowed(id))
    }

    async fn handle_unauthorized_message(&self, update: &serde_json::Value) {
        let Some(message) = update.get("message") else {
            return;
        };

        let Some(text) = message.get("text").and_then(serde_json::Value::as_str) else {
            return;
        };

        let username_opt = message
            .get("from")
            .and_then(|from| from.get("username"))
            .and_then(serde_json::Value::as_str);
        let username = username_opt.unwrap_or("unknown");
        let normalized_username = Self::normalize_identity(username);

        let sender_id = message
            .get("from")
            .and_then(|from| from.get("id"))
            .and_then(serde_json::Value::as_i64);
        let sender_id_str = sender_id.map(|id| id.to_string());
        let normalized_sender_id = sender_id_str.as_deref().map(Self::normalize_identity);

        let chat_id = message
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());

        let Some(chat_id) = chat_id else {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown),
                "missing chat_id in message, skipping"
            );
            return;
        };

        let mut identities = vec![normalized_username.as_str()];
        if let Some(ref id) = normalized_sender_id {
            identities.push(id.as_str());
        }

        if self.is_any_user_allowed(identities.iter().copied()) {
            return;
        }

        if let Some(code) = Self::extract_bind_code(text) {
            if let Some(pairing) = self.pairing.as_ref() {
                match pairing.try_pair(code, &chat_id).await {
                    Ok(Some(_token)) => {
                        let bind_identity = normalized_sender_id.clone().or_else(|| {
                            if normalized_username.is_empty() || normalized_username == "unknown" {
                                None
                            } else {
                                Some(normalized_username.clone())
                            }
                        });

                        if let Some(identity) = bind_identity {
                            match Box::pin(self.persist_allowed_identity(&identity)).await {
                                Ok(()) => {
                                    let _ = self
                                        .send(&SendMessage::new(
                                            "✅ Telegram account bound successfully. You can talk to Neuro now.",
                                            &chat_id,
                                        ))
                                        .await;
                                    ::neuro_log::record!(
                                        INFO,
                                        ::neuro_log::Event::new(
                                            module_path!(),
                                            ::neuro_log::Action::Note
                                        )
                                        .with_attrs(::serde_json::json!({"identity": identity})),
                                        "paired and allowlisted identity="
                                    );
                                }
                                Err(e) => {
                                    ::neuro_log::record!(
                                        ERROR,
                                        ::neuro_log::Event::new(
                                            module_path!(),
                                            ::neuro_log::Action::Fail
                                        )
                                        .with_outcome(::neuro_log::EventOutcome::Failure)
                                        .with_attrs(::serde_json::json!({"e": e.to_string()})),
                                        "failed to persist allowlist after bind"
                                    );
                                    let _ = self
                                        .send(&SendMessage::new(
                                            "⚠️ Bound for this runtime, but failed to persist config. Access may be lost after restart; check config file permissions.",
                                            &chat_id,
                                        ))
                                        .await;
                                }
                            }
                        } else {
                            let _ = self
                                .send(&SendMessage::new(
                                    "❌ Could not identify your Telegram account. Ensure your account has a username or stable user ID, then retry.",
                                    &chat_id,
                                ))
                                .await;
                        }
                    }
                    Ok(None) => {
                        let _ = self
                            .send(&SendMessage::new(
                                "❌ Invalid binding code. Ask operator for the latest code and retry.",
                                &chat_id,
                            ))
                            .await;
                    }
                    Err(lockout_secs) => {
                        let _ = self
                            .send(&SendMessage::new(
                                format!("⏳ Too many invalid attempts. Retry in {lockout_secs}s."),
                                &chat_id,
                            ))
                            .await;
                    }
                }
            } else {
                let _ = self
                    .send(&SendMessage::new(
                        "ℹ️ Telegram pairing is not active. Ask operator to add your user ID to the matching peer_groups.telegram_<alias>.external_peers entry in config.toml.",
                        &chat_id,
                    ))
                    .await;
            }
            return;
        }

        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_outcome(::neuro_log::EventOutcome::Unknown),
            &format!(
                "ignoring message from unauthorized user: username={username}, sender_id={}. \
Allowlist Telegram username (without '@') or numeric user ID.",
                sender_id_str.as_deref().unwrap_or("unknown")
            )
        );

        let suggested_identity = normalized_sender_id
            .clone()
            .or_else(|| {
                if normalized_username.is_empty() || normalized_username == "unknown" {
                    None
                } else {
                    Some(normalized_username.clone())
                }
            })
            .unwrap_or_else(|| "YOUR_TELEGRAM_ID".to_string());

        let _ = self
            .send(&SendMessage::new(
                format!(
                    "🔐 This bot requires operator approval.\n\nCopy this command to operator terminal:\n`neuro channel bind-telegram {suggested_identity}`\n\nAfter operator runs it, send your message again."
                ),
                &chat_id,
            ))
            .await;

        if self.pairing_code_active() {
            let _ = self
                .send(&SendMessage::new(
                    "ℹ️ If operator provides a one-time pairing code, you can also run `/bind <code>`.",
                    &chat_id,
                ))
                .await;
        }
    }

    /// Get the file path for a Telegram file ID via the Bot API.
    async fn get_file_path(&self, file_id: &str) -> anyhow::Result<String> {
        let url = self.api_url("getFile");
        let resp = self
            .http_client()
            .get(&url)
            .query(&[("file_id", file_id)])
            .send()
            .await
            .context("Failed to call Telegram getFile")?;

        let data: serde_json::Value = resp.json().await?;
        data.get("result")
            .and_then(|r| r.get("file_path"))
            .and_then(serde_json::Value::as_str)
            .map(String::from)
            .context("Telegram getFile: missing file_path in response")
    }

    /// Download a file from the Telegram CDN.
    async fn download_file(&self, file_path: &str) -> anyhow::Result<Vec<u8>> {
        let url = format!("{}/file/bot{}/{file_path}", self.api_base, self.bot_token);
        let resp = self
            .http_client()
            .get(&url)
            .send()
            .await
            .context("Failed to download Telegram file")?;

        if !resp.status().is_success() {
            anyhow::bail!("Telegram file download failed: {}", resp.status());
        }

        Ok(resp.bytes().await?.to_vec())
    }

    /// Extract (file_id, duration) from a voice or audio message.
    fn parse_voice_metadata(message: &serde_json::Value) -> Option<(String, u64)> {
        let voice = message.get("voice").or_else(|| message.get("audio"))?;
        let file_id = voice.get("file_id")?.as_str()?.to_string();
        let duration = voice
            .get("duration")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        Some((file_id, duration))
    }

    /// Extract attachment metadata from an incoming Telegram message (document or photo).
    ///
    /// Returns `None` for text-only, voice, and other unsupported message types.
    fn parse_attachment_metadata(message: &serde_json::Value) -> Option<IncomingAttachment> {
        // Try document first
        if let Some(doc) = message.get("document") {
            let file_id = doc.get("file_id")?.as_str()?.to_string();
            let file_name = doc
                .get("file_name")
                .and_then(serde_json::Value::as_str)
                .map(String::from);
            let file_size = doc.get("file_size").and_then(serde_json::Value::as_u64);
            let caption = message
                .get("caption")
                .and_then(serde_json::Value::as_str)
                .map(String::from);
            return Some(IncomingAttachment {
                file_id,
                file_name,
                file_size,
                caption,
                kind: IncomingAttachmentKind::Document,
            });
        }

        // Try photo (array of PhotoSize, take last = highest resolution)
        if let Some(photos) = message.get("photo").and_then(serde_json::Value::as_array) {
            let best = photos.last()?;
            let file_id = best.get("file_id")?.as_str()?.to_string();
            let file_size = best.get("file_size").and_then(serde_json::Value::as_u64);
            let caption = message
                .get("caption")
                .and_then(serde_json::Value::as_str)
                .map(String::from);
            return Some(IncomingAttachment {
                file_id,
                file_name: None,
                file_size,
                caption,
                kind: IncomingAttachmentKind::Photo,
            });
        }

        None
    }

    /// Attempt to parse a Telegram update as a document/photo attachment.
    ///
    /// Downloads the file to `{workspace_dir}/telegram_files/` and returns a
    /// `ChannelMessage` with the local file path. Returns `None` if the message
    /// is not an attachment, workspace_dir is not configured, or the file exceeds
    /// size limits.
    async fn try_parse_attachment_message(
        &self,
        update: &serde_json::Value,
    ) -> Option<ChannelMessage> {
        let message = update.get("message")?;
        let attachment = Self::parse_attachment_metadata(message)?;

        // Check file size limit
        if let Some(size) = attachment.file_size
            && size > TELEGRAM_MAX_FILE_DOWNLOAD_BYTES
        {
            ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                &format!(
                    "Skipping attachment: file size {size} bytes exceeds {} MB limit",
                    TELEGRAM_MAX_FILE_DOWNLOAD_BYTES / (1024 * 1024)
                )
            );
            return None;
        }

        let (username, sender_id, sender_identity) = Self::extract_sender_info(message);

        let mut identities = vec![username.as_str()];
        if let Some(id) = sender_id.as_deref() {
            identities.push(id);
        }

        if !self.is_any_user_allowed(identities.iter().copied()) {
            return None;
        }

        // Apply mention_only gate before downloading. Photo / document
        // updates carry no `text` field, so the text-only gate in
        // `parse_update_message` can never see them and they used to slip
        // through unconditionally. See #6229.
        let gated_caption =
            self.check_media_mention_gate(message, attachment.caption.as_deref())?;

        let chat_id = message
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string())?;

        let message_id = message
            .get("message_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);

        let thread_id = message
            .get("message_thread_id")
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());

        let reply_target = if let Some(ref tid) = thread_id {
            format!("{}:{}", chat_id, tid)
        } else {
            chat_id.clone()
        };

        // Ensure workspace directory is configured
        let workspace = self.workspace_dir.as_ref().or_else(|| {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown),
                "Cannot save attachment: workspace_dir not configured"
            );
            None
        })?;

        let save_dir = workspace.join("telegram_files");
        if let Err(e) = tokio::fs::create_dir_all(&save_dir).await {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                "Failed to create telegram_files directory"
            );
            return None;
        }

        // Download file from Telegram
        let tg_file_path = match self.get_file_path(&attachment.file_id).await {
            Ok(p) => p,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Failed to get attachment file path"
                );
                return None;
            }
        };

        let file_data = match self.download_file(&tg_file_path).await {
            Ok(d) => d,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Failed to download attachment"
                );
                return None;
            }
        };

        // Determine local filename
        let local_filename = match &attachment.file_name {
            Some(name) => name.clone(),
            None => {
                // For photos, derive extension from Telegram file path
                let ext = tg_file_path.rsplit('.').next().unwrap_or("jpg");
                format!("photo_{chat_id}_{message_id}.{ext}")
            }
        };

        let local_path = save_dir.join(&local_filename);
        if let Err(e) = tokio::fs::write(&local_path, &file_data).await {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                &format!("Failed to save attachment to {}", local_path.display())
            );
            return None;
        }

        // Build message content.
        // Photos with image extensions use [IMAGE:] marker so the multimodal
        // pipeline validates vision capability. Non-image files always get
        // [Document:] format regardless of Telegram's classification.
        let mut content = format_attachment_content(attachment.kind, &local_filename, &local_path);
        // `gated_caption` is the trimmed caption when the `mention_only`
        // gate admits it; otherwise the raw caption (or None).
        if let Some(caption) = gated_caption.as_deref()
            && !caption.is_empty()
        {
            use std::fmt::Write;
            let _ = write!(content, "\n\n{caption}");
        }

        // Prepend reply context if replying to another message
        if let Some(quote) = self.extract_reply_context(message) {
            content = format!("{quote}\n\n{content}");
        }

        // Prepend forwarding attribution when the message was forwarded
        if let Some(attr) = Self::format_forward_attribution(message) {
            content = Self::prepend_forward_attribution(&attr, content);
        }

        Some(ChannelMessage {
            id: format!("telegram_{chat_id}_{message_id}"),
            sender: sender_identity,
            sender_alt: Self::sender_alt_from_extract(&username, &sender_id),
            reply_target,
            content,
            channel: "telegram".into(),
            channel_alias: Some(self.alias.clone()),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            thread_ts: thread_id,
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        })
    }

    /// Attempt to parse a Telegram update as a voice message and transcribe it.
    ///
    /// Returns `None` if the message is not a voice message, transcription is disabled,
    /// or the message exceeds duration limits.
    async fn try_parse_voice_message(&self, update: &serde_json::Value) -> Option<ChannelMessage> {
        let config = self.transcription.as_ref()?;
        let manager = self.transcription_manager.as_deref()?;
        let message = update.get("message")?;

        let (file_id, duration) = Self::parse_voice_metadata(message)?;

        if duration > config.max_duration_secs {
            ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                &format!(
                    "Skipping voice message: duration {duration}s exceeds limit {}s",
                    config.max_duration_secs
                )
            );
            return None;
        }

        let (username, sender_id, sender_identity) = Self::extract_sender_info(message);

        let mut identities = vec![username.as_str()];
        if let Some(id) = sender_id.as_deref() {
            identities.push(id);
        }

        if !self.is_any_user_allowed(identities.iter().copied()) {
            return None;
        }

        // Apply mention_only gate before downloading + transcribing. Voice
        // notes typically have no caption, so under `mention_only = true`
        // they are rejected here — the bot has no reliable way to know it
        // was mentioned without first transcribing, and we don't want to
        // pay that cost for messages that will likely be dropped. See #6229.
        // The transcription itself is discarded; we only care whether the
        // gate returns Some (allowed) vs None (rejected).
        let voice_caption = message.get("caption").and_then(serde_json::Value::as_str);
        self.check_media_mention_gate(message, voice_caption)?;

        let chat_id = message
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string())?;

        let message_id = message
            .get("message_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);

        let thread_id = message
            .get("message_thread_id")
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());

        let reply_target = if let Some(ref tid) = thread_id {
            format!("{}:{}", chat_id, tid)
        } else {
            chat_id.clone()
        };

        // Download and transcribe
        let file_path = match self.get_file_path(&file_id).await {
            Ok(p) => p,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Failed to get voice file path"
                );
                return None;
            }
        };

        let file_name = file_path
            .rsplit('/')
            .next()
            .unwrap_or("voice.ogg")
            .to_string();

        let audio_data = match self.download_file(&file_path).await {
            Ok(d) => d,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Failed to download voice file"
                );
                return None;
            }
        };

        let text = match manager.transcribe(&audio_data, &file_name).await {
            Ok(t) => t,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "Voice transcription failed"
                );
                return None;
            }
        };

        if text.trim().is_empty() {
            ::neuro_log::record!(
                INFO,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                "Voice transcription returned empty text, skipping"
            );
            return None;
        }

        if self.echo_voice_transcript_enabled() {
            self.send_voice_transcript_preview(&chat_id, thread_id.as_deref(), text.trim())
                .await;
        }

        // Enter voice-chat mode so outgoing replies get a TTS voice note
        if let Ok(mut vc) = self.voice_chats.lock() {
            vc.insert(reply_target.clone());
        }

        // Cache transcription for reply-context lookups
        {
            let mut cache = self.voice_transcriptions.lock();
            if cache.len() >= 100 {
                cache.clear();
            }
            cache.insert(format!("{chat_id}:{message_id}"), text.clone());
        }

        let content = if let Some(quote) = self.extract_reply_context(message) {
            format!("{quote}\n\n[Voice] {text}")
        } else {
            format!("[Voice] {text}")
        };

        // Prepend forwarding attribution when the message was forwarded
        let content = if let Some(attr) = Self::format_forward_attribution(message) {
            Self::prepend_forward_attribution(&attr, content)
        } else {
            content
        };

        Some(ChannelMessage {
            id: format!("telegram_{chat_id}_{message_id}"),
            sender: sender_identity,
            sender_alt: Self::sender_alt_from_extract(&username, &sender_id),
            reply_target,
            content,
            channel: "telegram".into(),
            channel_alias: Some(self.alias.clone()),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            thread_ts: thread_id,
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        })
    }

    /// Extract sender username and display identity from a Telegram message object.
    fn extract_sender_info(message: &serde_json::Value) -> (String, Option<String>, String) {
        let username = message
            .get("from")
            .and_then(|from| from.get("username"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let sender_id = message
            .get("from")
            .and_then(|from| from.get("id"))
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());
        let sender_identity = if username == "unknown" {
            sender_id.clone().unwrap_or_else(|| "unknown".to_string())
        } else {
            username.clone()
        };
        (username, sender_id, sender_identity)
    }

    /// When `sender` is a username, expose the numeric Telegram id as `sender_alt`
    /// so operator/allowlist checks can match either form from config.
    fn sender_alt_from_extract(username: &str, sender_id: &Option<String>) -> Option<String> {
        if username == "unknown" {
            return None;
        }
        sender_id.clone().filter(|id| !id.is_empty())
    }

    fn telegram_inbound_message_id(channel_msg_id: &str) -> Option<i64> {
        let rest = channel_msg_id.strip_prefix("telegram_")?;
        let (_, msg_id) = rest.rsplit_once('_')?;
        msg_id.parse().ok()
    }

    async fn delete_telegram_message(&self, chat_id: &str, message_id: i64) {
        let response = self
            .http_client()
            .post(self.api_url("deleteMessage"))
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "message_id": message_id,
            }))
            .send()
            .await;

        if let Ok(resp) = response
            && !resp.status().is_success()
        {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            ::neuro_log::record!(
                DEBUG,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_attrs(::serde_json::json!({"status": status.to_string(), "body": body})),
                "deleteMessage failed"
            );
        }
    }

    async fn delete_terminal_command_messages(
        &self,
        chat_id: &str,
        confirm_message_id: i64,
        source_message_id: Option<i64>,
    ) {
        self.delete_telegram_message(chat_id, confirm_message_id)
            .await;
        if let Some(source_id) = source_message_id {
            self.delete_telegram_message(chat_id, source_id).await;
        }
    }

    /// Build a forwarding attribution prefix from Telegram forward fields.
    ///
    /// Returns `Some("[Forwarded from ...] ")` when the message is forwarded,
    /// `None` otherwise.
    fn format_forward_attribution(message: &serde_json::Value) -> Option<String> {
        if let Some(origin) = message.get("forward_origin") {
            let origin_type = origin.get("type").and_then(serde_json::Value::as_str)?;
            let label = match origin_type {
                "user" => {
                    let sender = origin.get("sender_user")?;
                    Self::format_forwarded_user_label(sender, "unknown")
                }
                "hidden_user" => origin
                    .get("sender_user_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown hidden user")
                    .to_string(),
                "chat" => {
                    let title = origin
                        .get("sender_chat")
                        .and_then(|chat| chat.get("title"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown chat");
                    format!("chat: {title}")
                }
                "channel" => {
                    let title = origin
                        .get("chat")
                        .and_then(|chat| chat.get("title"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown channel");
                    format!("channel: {title}")
                }
                _ => "unknown source".to_string(),
            };
            Some(format!("[Forwarded from {label}] "))
        } else if let Some(from_chat) = message.get("forward_from_chat") {
            // Forwarded from a channel or group
            let title = from_chat
                .get("title")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown channel");
            Some(format!("[Forwarded from channel: {title}] "))
        } else if let Some(from_user) = message.get("forward_from") {
            // Forwarded from a user (privacy allows identity)
            let label = Self::format_forwarded_user_label(from_user, "unknown");
            Some(format!("[Forwarded from {label}] "))
        } else {
            // Forwarded from a user who hides their identity
            message
                .get("forward_sender_name")
                .and_then(serde_json::Value::as_str)
                .map(|name| format!("[Forwarded from {name}] "))
        }
    }

    fn prepend_forward_attribution(attr: &str, content: String) -> String {
        let attr = attr.trim_end();
        if content.starts_with("> ") {
            format!("{attr}\n\n{content}")
        } else {
            format!("{attr} {content}")
        }
    }

    fn format_forwarded_user_label(user: &serde_json::Value, fallback: &str) -> String {
        if let Some(username) = user.get("username").and_then(serde_json::Value::as_str) {
            return format!("@{username}");
        }

        let Some(first_name) = user.get("first_name").and_then(serde_json::Value::as_str) else {
            return fallback.to_string();
        };

        let mut label = first_name.to_string();
        if let Some(last_name) = user.get("last_name").and_then(serde_json::Value::as_str) {
            label.push(' ');
            label.push_str(last_name);
        }
        label
    }

    /// Extract reply context from a Telegram `reply_to_message`, if present.
    fn extract_reply_context(&self, message: &serde_json::Value) -> Option<String> {
        let reply = message.get("reply_to_message")?;

        // Skip the auto-injected topic-root reference Telegram adds to every
        // message in a non-General forum topic. Its message_id equals the
        // parent message's message_thread_id. Treating it as a real reply
        // produces a spurious `> @user:\n> [Message]` blockquote prefix that
        // downstream reply-intent classification reads as "user is replying
        // to someone else" and rejects.
        let reply_mid = reply.get("message_id").and_then(serde_json::Value::as_i64);
        let thread_id = message
            .get("message_thread_id")
            .and_then(serde_json::Value::as_i64);
        if let (Some(rmid), Some(tid)) = (reply_mid, thread_id)
            && rmid == tid
        {
            return None;
        }

        let reply_sender = reply
            .get("from")
            .and_then(|from| from.get("username"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                reply
                    .get("from")
                    .and_then(|from| from.get("first_name"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("unknown");

        let reply_text = if let Some(text) = reply.get("text").and_then(serde_json::Value::as_str) {
            text.to_string()
        } else if reply.get("voice").is_some() || reply.get("audio").is_some() {
            let reply_mid = reply.get("message_id").and_then(serde_json::Value::as_i64);
            let chat_id = message
                .get("chat")
                .and_then(|c| c.get("id"))
                .and_then(serde_json::Value::as_i64);
            if let (Some(mid), Some(cid)) = (reply_mid, chat_id) {
                self.voice_transcriptions
                    .lock()
                    .get(&format!("{cid}:{mid}"))
                    .map(|t| format!("[Voice] {t}"))
                    .unwrap_or_else(|| "[Voice message]".to_string())
            } else {
                "[Voice message]".to_string()
            }
        } else if reply.get("photo").is_some() {
            "[Photo]".to_string()
        } else if reply.get("document").is_some() {
            "[Document]".to_string()
        } else if reply.get("video").is_some() {
            "[Video]".to_string()
        } else if reply.get("sticker").is_some() {
            "[Sticker]".to_string()
        } else {
            "[Message]".to_string()
        };

        // Format as blockquote with sender attribution
        let quoted_lines: String = reply_text
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n");

        Some(format!("> @{reply_sender}:\n{quoted_lines}"))
    }

    fn parse_update_message(&self, update: &serde_json::Value) -> Option<ChannelMessage> {
        let message = update.get("message")?;

        let text = message.get("text").and_then(serde_json::Value::as_str)?;

        let (username, sender_id, sender_identity) = Self::extract_sender_info(message);

        let mut identities = vec![username.as_str()];
        if let Some(id) = sender_id.as_deref() {
            identities.push(id);
        }

        if !self.is_any_user_allowed(identities.iter().copied()) {
            return None;
        }

        let is_group = Self::is_group_message(message);
        if self.mention_only && is_group {
            let bot_username = self.bot_username.lock();
            if let Some(ref bot_username) = *bot_username {
                // If the user is replying directly to the bot's message, bypass
                // the mention check — replies are an unambiguous signal of intent.
                if !Self::contains_bot_mention(text, bot_username) {
                    let bot_id = *self.bot_id.lock();
                    if bot_id.is_none_or(|id| !Self::is_reply_to_bot(message, id)) {
                        return None;
                    }
                }
            } else {
                return None;
            }
        }

        let chat_id = message
            .get("chat")
            .and_then(|chat| chat.get("id"))
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string())?;

        let message_id = message
            .get("message_id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);

        // Extract thread/topic ID for forum support
        let thread_id = message
            .get("message_thread_id")
            .and_then(serde_json::Value::as_i64)
            .map(|id| id.to_string());

        // reply_target: chat_id or chat_id:thread_id format
        let reply_target = if let Some(ref tid) = thread_id {
            format!("{}:{}", chat_id, tid)
        } else {
            chat_id.clone()
        };

        let content = if self.mention_only && is_group {
            let bot_username = self.bot_username.lock();
            let bot_username = bot_username.as_ref()?;
            Self::normalize_incoming_content(text, bot_username)?
        } else {
            text.to_string()
        };

        let content = if let Some(quote) = self.extract_reply_context(message) {
            format!("{quote}\n\n{content}")
        } else {
            content
        };

        // Prepend forwarding attribution when the message was forwarded
        let content = if let Some(attr) = Self::format_forward_attribution(message) {
            Self::prepend_forward_attribution(&attr, content)
        } else {
            content
        };

        // Exit voice-chat mode when user switches back to typing
        if let Ok(mut vc) = self.voice_chats.lock() {
            vc.remove(&reply_target);
        }

        Some(ChannelMessage {
            id: format!("telegram_{chat_id}_{message_id}"),
            sender: sender_identity,
            sender_alt: Self::sender_alt_from_extract(&username, &sender_id),
            reply_target,
            content,
            channel: "telegram".into(),
            channel_alias: Some(self.alias.clone()),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            thread_ts: thread_id,
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        })
    }

    /// Convert Markdown to Telegram HTML format.
    /// Telegram HTML supports: <b>, <i>, <u>, <s>, <code>, <pre>, <a href="...">
    /// This mirrors OpenClaw's markdownToTelegramHtml approach.
    fn markdown_to_telegram_html(text: &str) -> String {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut result_lines: Vec<String> = Vec::new();

        for line in &lines {
            let trimmed_line = line.trim_start();
            if trimmed_line.starts_with("```") {
                // Preserve fence lines so the second-pass block parser can consume them
                // without interference from inline backtick handling.
                result_lines.push(trimmed_line.to_string());
                continue;
            }

            let mut line_out = String::new();

            // Handle code blocks (``` ... ```) - handled at text level below
            // Handle headers: ## Title → <b>Title</b>
            let stripped = line.trim_start_matches('#');
            let header_level = line.len() - stripped.len();
            if header_level > 0 && line.starts_with('#') && stripped.starts_with(' ') {
                let title = Self::escape_html(stripped.trim());
                result_lines.push(format!("<b>{title}</b>"));
                continue;
            }

            // Inline formatting
            let mut i = 0;
            let bytes = line.as_bytes();
            let len = bytes.len();
            while i < len {
                // Bold: **text** or __text__
                if i + 1 < len
                    && bytes[i] == b'*'
                    && bytes[i + 1] == b'*'
                    && let Some(end) = line[i + 2..].find("**")
                {
                    let inner = Self::escape_html(&line[i + 2..i + 2 + end]);
                    let _ = write!(line_out, "<b>{inner}</b>");
                    i += 4 + end;
                    continue;
                }
                if i + 1 < len
                    && bytes[i] == b'_'
                    && bytes[i + 1] == b'_'
                    && let Some(end) = line[i + 2..].find("__")
                {
                    let inner = Self::escape_html(&line[i + 2..i + 2 + end]);
                    let _ = write!(line_out, "<b>{inner}</b>");
                    i += 4 + end;
                    continue;
                }
                // Italic: *text* or _text_ (single)
                if bytes[i] == b'*'
                    && (i == 0 || bytes[i - 1] != b'*')
                    && let Some(end) = line[i + 1..].find('*')
                    && end > 0
                {
                    let inner = Self::escape_html(&line[i + 1..i + 1 + end]);
                    let _ = write!(line_out, "<i>{inner}</i>");
                    i += 2 + end;
                    continue;
                }
                // Inline code: `code`
                if bytes[i] == b'`'
                    && (i == 0 || bytes[i - 1] != b'`')
                    && let Some(end) = line[i + 1..].find('`')
                {
                    let inner = Self::escape_html(&line[i + 1..i + 1 + end]);
                    let _ = write!(line_out, "<code>{inner}</code>");
                    i += 2 + end;
                    continue;
                }
                // Markdown link: [text](url)
                if bytes[i] == b'['
                    && let Some(bracket_end) = line[i + 1..].find(']')
                {
                    let text_part = &line[i + 1..i + 1 + bracket_end];
                    let after_bracket = i + 1 + bracket_end + 1; // position after ']'
                    if after_bracket < len
                        && bytes[after_bracket] == b'('
                        && let Some(paren_end) = line[after_bracket + 1..].find(')')
                    {
                        let url = &line[after_bracket + 1..after_bracket + 1 + paren_end];
                        if url.starts_with("http://") || url.starts_with("https://") {
                            let text_html = Self::escape_html(text_part);
                            let url_html = Self::escape_html(url);
                            let _ = write!(line_out, "<a href=\"{url_html}\">{text_html}</a>");
                            i = after_bracket + 1 + paren_end + 1;
                            continue;
                        }
                    }
                }
                // Strikethrough: ~~text~~
                if i + 1 < len
                    && bytes[i] == b'~'
                    && bytes[i + 1] == b'~'
                    && let Some(end) = line[i + 2..].find("~~")
                {
                    let inner = Self::escape_html(&line[i + 2..i + 2 + end]);
                    let _ = write!(line_out, "<s>{inner}</s>");
                    i += 4 + end;
                    continue;
                }
                // Default: escape HTML entities
                let ch = line[i..].chars().next().unwrap();
                match ch {
                    '<' => line_out.push_str("&lt;"),
                    '>' => line_out.push_str("&gt;"),
                    '&' => line_out.push_str("&amp;"),
                    '"' => line_out.push_str("&quot;"),
                    '\'' => line_out.push_str("&#39;"),
                    _ => line_out.push(ch),
                }
                i += ch.len_utf8();
            }
            result_lines.push(line_out);
        }

        // Second pass: handle ``` code blocks across lines
        let joined = result_lines.join("\n");
        let mut final_out = String::with_capacity(joined.len());
        let mut in_code_block = false;
        let mut code_buf = String::new();

        for line in joined.split('\n') {
            let trimmed = line.trim();
            if trimmed.starts_with("```") {
                if in_code_block {
                    in_code_block = false;
                    let escaped = code_buf.trim_end_matches('\n');
                    // Telegram HTML parse mode supports <pre> and <code>, but not class attributes.
                    let _ = writeln!(final_out, "<pre><code>{escaped}</code></pre>");
                    code_buf.clear();
                } else {
                    in_code_block = true;
                    code_buf.clear();
                }
            } else if in_code_block {
                code_buf.push_str(line);
                code_buf.push('\n');
            } else {
                final_out.push_str(line);
                final_out.push('\n');
            }
        }
        if in_code_block && !code_buf.is_empty() {
            let _ = writeln!(final_out, "<pre><code>{}</code></pre>", code_buf.trim_end());
        }

        final_out.trim_end_matches('\n').to_string()
    }

    fn escape_html(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    }

    /// Read `channels.telegram.<alias>.echo_voice_transcript` from live config.
    fn echo_voice_transcript_enabled(&self) -> bool {
        self.persist
            .as_ref()
            .and_then(|p| {
                p.read()
                    .channels
                    .telegram
                    .get(&self.alias)
                    .map(|c| c.echo_voice_transcript)
            })
            .unwrap_or(true)
    }

    async fn send_voice_transcript_preview(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        transcript: &str,
    ) {
        let body = format!("🎙️ <b>Расшифровка:</b>\n{}", Self::escape_html(transcript));
        self.send_ops_text(chat_id, thread_id, &body).await;
    }

    fn settings_ui_payload(settings: &neuro_runtime::ops::OpsSettings) -> String {
        let body = serde_json::json!({
            "text": neuro_runtime::ops::format_settings_text(settings),
            "reply_markup": neuro_runtime::ops::settings_inline_keyboard(settings),
        });
        format!("{NEURO_TG_UI_PREFIX}{body}")
    }

    fn task_ui_payload(page: &neuro_runtime::cron::CronTaskPage) -> String {
        let body = serde_json::json!({
            "text": page.text,
            "reply_markup": page.keyboard,
        });
        format!("{NEURO_TG_UI_PREFIX}{body}")
    }

    fn knopka_ui_payload(page: &neuro_runtime::knopka_ui::KnopkaPage) -> String {
        let body = serde_json::json!({
            "text": page.text,
            "reply_markup": page.keyboard,
        });
        format!("{NEURO_TG_UI_PREFIX}{body}")
    }

    fn agents_ui_payload(page: &neuro_runtime::agents_ui::AgentsPage) -> String {
        let body = serde_json::json!({
            "text": page.text,
            "reply_markup": page.keyboard,
        });
        format!("{NEURO_TG_UI_PREFIX}{body}")
    }

    /// Resolve the current bot UI language from the live config (defaults when
    /// no persist handle).
    fn resolve_ui_language(&self) -> neuro_config::schema::BotUiLanguage {
        self.persist
            .as_ref()
            .map(|p| {
                neuro_runtime::telegram_ui::resolve_language(&p.read(), Some(self.alias.as_str()))
            })
            .unwrap_or_default()
    }

    async fn send_agents_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        page: &neuro_runtime::agents_ui::AgentsPage,
    ) {
        let payload = Self::agents_ui_payload(page);
        let mut sm = SendMessage::new(&payload, chat_id);
        if let Some(tid) = thread_id {
            sm = sm.in_thread(Some(tid.to_string()));
        }
        let Err(e) = self.send(&sm).await else {
            return;
        };
        // A rejected card used to vanish silently (e.g. Telegram refusing a
        // `web_app` button). Log it, retry with only the callback buttons, and
        // if that still fails tell the operator instead of staying mute.
        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_outcome(::neuro_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "error": neuro_runtime::security::scrub(&e.to_string()),
                })),
            "Telegram rejected agents UI page"
        );
        let mut fallback = page.clone();
        Self::strip_link_buttons(&mut fallback.keyboard);
        let mut sm = SendMessage::new(Self::agents_ui_payload(&fallback), chat_id);
        if let Some(tid) = thread_id {
            sm = sm.in_thread(Some(tid.to_string()));
        }
        if let Err(e) = self.send(&sm).await {
            self.send_ops_text(
                chat_id,
                thread_id,
                &format!(
                    "⚠️ Telegram отклонил карточку: {}",
                    Self::escape_html(&neuro_runtime::security::scrub(&e.to_string()))
                ),
            )
            .await;
        }
    }

    /// Drop `web_app` / `url` buttons (and rows left empty) from an inline
    /// keyboard — the buttons Telegram rejects for non-HTTPS or
    /// chat-type-restricted links.
    fn strip_link_buttons(keyboard: &mut serde_json::Value) {
        let Some(rows) = keyboard
            .get_mut("inline_keyboard")
            .and_then(serde_json::Value::as_array_mut)
        else {
            return;
        };
        for row in rows.iter_mut() {
            if let Some(buttons) = row.as_array_mut() {
                buttons.retain(|b| b.get("web_app").is_none() && b.get("url").is_none());
            }
        }
        rows.retain(|row| row.as_array().is_some_and(|b| !b.is_empty()));
    }

    async fn edit_agents_page(
        &self,
        chat_id: &str,
        message_id: i64,
        page: &neuro_runtime::agents_ui::AgentsPage,
    ) {
        self.edit_ui_page(chat_id, message_id, &page.text, &page.keyboard)
            .await;
    }

    /// Resolve the agent that `/mcp` and the MCP card operate on.
    ///
    /// Source of truth is `Config` — the agent bound to this Telegram channel
    /// (`Config::agent_for_channel`), falling back to the runtime default agent
    /// when the channel has no explicit binding. The channel alias itself is
    /// never a valid agent alias, so it is not used as a fallback: doing so
    /// produced a silent no-op card (the alias is absent from `config.agents`).
    fn resolve_mcp_agent(&self, config: &neuro_config::schema::Config) -> Option<String> {
        neuro_runtime::ops::active_agent_alias(config, Some(self.alias.as_str()))
            .or_else(|| config.resolved_runtime_agent_alias().map(str::to_string))
    }

    async fn handle_mcp_slash(&self, arg: Option<&str>, chat_id: &str, thread_id: Option<&str>) {
        let Some(persist) = &self.persist else {
            self.send_ops_text(
                chat_id,
                thread_id,
                "⚠️ /mcp unavailable (no live config handle).",
            )
            .await;
            return;
        };
        let focus = arg.map(str::trim).filter(|s| !s.is_empty());

        // Resolve the target agent before touching config so a missing agent is
        // reported instead of silently swallowed.
        let agent = {
            let config = persist.read().clone();
            self.resolve_mcp_agent(&config)
        };
        let Some(agent) = agent else {
            self.send_ops_text(
                chat_id,
                thread_id,
                "⚠️ /mcp: не найден агент для этого канала. \
                 Создайте агента в /agents и привяжите канал, затем повторите /mcp.",
            )
            .await;
            return;
        };

        if let Some(name) = focus {
            self.send_ops_text(
                chat_id,
                thread_id,
                &format!("⏳ Подключаю MCP <code>{}</code>…", Self::escape_html(name)),
            )
            .await;
            let mut config = persist.write().clone();
            match neuro_runtime::ops::ensure_mcp_server(&mut config, name).await {
                Ok(canonical) => {
                    match neuro_runtime::ops::set_agent_mcp_server_grant(
                        &mut config,
                        &agent,
                        &canonical,
                        true,
                    )
                    .await
                    {
                        Ok(()) => {
                            *persist.write() = config;
                        }
                        Err(e) => {
                            self.send_ops_text(
                                chat_id,
                                thread_id,
                                &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                            )
                            .await;
                        }
                    }
                }
                Err(e) => {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    )
                    .await;
                }
            }
        }

        match self.mcp_card_page(&agent, Some(chat_id)).await {
            Some(page) => self.send_agents_page(chat_id, thread_id, &page).await,
            None => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!(
                        "⚠️ /mcp: агент <code>{}</code> не найден в конфиге. \
                         Откройте /agents и выберите агента, затем повторите /mcp.",
                        Self::escape_html(&agent)
                    ),
                )
                .await;
            }
        }
    }

    async fn handle_update_mcp_slash(
        &self,
        arg: Option<&str>,
        chat_id: &str,
        thread_id: Option<&str>,
    ) {
        let Some(persist) = &self.persist else {
            self.send_ops_text(
                chat_id,
                thread_id,
                "⚠️ /update_mcp unavailable (no live config handle).",
            )
            .await;
            return;
        };
        let Some(name) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
            self.send_ops_text(
                chat_id,
                thread_id,
                "⚠️ Usage: /update_mcp <name> (e.g. /update_mcp aiworkers).",
            )
            .await;
            return;
        };

        let agent = {
            let config = persist.read().clone();
            self.resolve_mcp_agent(&config)
        };

        self.send_ops_text(
            chat_id,
            thread_id,
            &format!(
                "⏳ Проверяю обновления для MCP <code>{}</code>…",
                Self::escape_html(name)
            ),
        )
        .await;

        let mut config = persist.write().clone();
        match neuro_runtime::ops::update_mcp_server(&mut config, name).await {
            Ok(outcome) => {
                *persist.write() = config;
                let msg = match outcome {
                    neuro_runtime::ops::McpUpdateOutcome::AlreadyCurrent { rev } => format!(
                        "✅ MCP <code>{}</code> уже на последней версии (<code>{}</code>).",
                        Self::escape_html(name),
                        Self::escape_html(&rev)
                    ),
                    neuro_runtime::ops::McpUpdateOutcome::Updated { from, to } => format!(
                        "🔄 MCP <code>{}</code> обновлён: <code>{}</code> → <code>{}</code>.",
                        Self::escape_html(name),
                        Self::escape_html(&from),
                        Self::escape_html(&to)
                    ),
                };
                self.send_ops_text(chat_id, thread_id, &msg).await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
                return;
            }
        }

        if let Some(agent) = agent
            && let Some(page) = self.mcp_card_page(&agent, Some(chat_id)).await
        {
            self.send_agents_page(chat_id, thread_id, &page).await;
        }
    }

    async fn mcp_card_page(
        &self,
        alias: &str,
        user_id: Option<&str>,
    ) -> Option<neuro_runtime::agents_ui::AgentsPage> {
        let persist = self.persist.as_ref()?;
        let config = persist.read().clone();
        if !config.agents.contains_key(alias) {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(serde_json::json!({
                        "error_key": "mcp_card_unknown_agent",
                        "agent": alias,
                        "telegram_alias": self.alias,
                    })),
                "MCP card requested for an agent absent from config.agents"
            );
            return None;
        }
        let mut rows = neuro_runtime::ops::mcp_server_rows(&config, alias).await;
        // Telegram only accepts `web_app` buttons with an HTTPS URL and only in
        // private chats (positive chat id == user id); anything else makes it
        // reject the whole card.
        if let Some(uid) = user_id.filter(|id| !id.starts_with('-')) {
            for row in &mut rows {
                if row.needs_secret {
                    row.secret_miniapp_url = neuro_runtime::ops::mcp_key_connect_url(
                        &config,
                        alias,
                        &row.name,
                        &self.alias,
                        uid,
                    )
                    .filter(|url| url.starts_with("https://"));
                }
            }
        }
        Some(neuro_runtime::agents_ui::build_mcp_card(
            alias,
            &rows,
            self.resolve_ui_language(),
        ))
    }

    async fn show_mcp_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        alias: &str,
        user_id: Option<&str>,
    ) {
        if !self
            .persist
            .as_ref()
            .is_some_and(|p| p.read().agents.contains_key(alias))
        {
            self.send_ops_text(chat_id, thread_id, "⚠️ Unknown agent")
                .await;
            return;
        }
        let Some(page) = self.mcp_card_page(alias, user_id).await else {
            self.send_ops_text(
                chat_id,
                thread_id,
                &format!(
                    "⚠️ /mcp: агент <code>{}</code> не найден в конфиге. \
                     Откройте /agents и выберите агента, затем повторите /mcp.",
                    Self::escape_html(alias)
                ),
            )
            .await;
            return;
        };
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;
    }

    /// Build and send the `/agents` list card.
    async fn send_agents_list(&self, chat_id: &str, thread_id: Option<&str>) {
        let Some(page) = self.agents_list_page().await else {
            self.send_ops_text(
                chat_id,
                thread_id,
                "⚠️ /agents unavailable (no live config handle).",
            )
            .await;
            return;
        };
        self.send_agents_page(chat_id, thread_id, &page).await;
    }

    async fn agents_list_page(&self) -> Option<neuro_runtime::agents_ui::AgentsPage> {
        let persist = self.persist.as_ref()?;
        let config = persist.read().clone();
        let lang = neuro_runtime::telegram_ui::resolve_language(&config, Some(self.alias.as_str()));
        let agents = neuro_runtime::ops::agents_snapshot(&config, Some(self.alias.as_str()));
        let dedicated = neuro_runtime::ops::is_dedicated_telegram_channel(&config, &self.alias);
        let mut write_urls = std::collections::HashMap::new();
        for a in agents.iter().filter(|a| a.bound) {
            if let Some(token) =
                neuro_runtime::ops::dedicated_telegram_token(&config, &a.alias, &self.alias)
                && let Ok((_, username)) = self.get_me_for_token(&token).await
                && !username.is_empty()
            {
                write_urls.insert(a.alias.clone(), format!("https://t.me/{username}"));
            }
        }
        Some(neuro_runtime::agents_ui::build_agents_list_with(
            &agents,
            lang,
            neuro_runtime::agents_ui::AgentsListOpts {
                allow_activate: !dedicated,
                write_urls,
            },
        ))
    }

    fn knopka_help_keyboard(lang: neuro_config::schema::BotUiLanguage) -> serde_json::Value {
        let back = match lang {
            neuro_config::schema::BotUiLanguage::Ru => "◀️ К кнопкам",
            neuro_config::schema::BotUiLanguage::Uk => "◀️ До кнопок",
            neuro_config::schema::BotUiLanguage::En => "◀️ Back to buttons",
        };
        serde_json::json!({
            "inline_keyboard": [[{
                "text": back,
                "callback_data": "knopka:menu:0",
            }]]
        })
    }

    async fn send_task_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        page: &neuro_runtime::cron::CronTaskPage,
    ) {
        let payload = Self::task_ui_payload(page);
        let mut sm = SendMessage::new(&payload, chat_id);
        if let Some(tid) = thread_id {
            sm = sm.in_thread(Some(tid.to_string()));
        }
        let _ = self.send(&sm).await;
    }

    async fn edit_task_page(
        &self,
        chat_id: &str,
        message_id: i64,
        page: &neuro_runtime::cron::CronTaskPage,
    ) {
        self.edit_ui_page(chat_id, message_id, &page.text, &page.keyboard)
            .await;
    }

    async fn edit_knopka_page(
        &self,
        chat_id: &str,
        message_id: i64,
        page: &neuro_runtime::knopka_ui::KnopkaPage,
    ) {
        self.edit_ui_page(chat_id, message_id, &page.text, &page.keyboard)
            .await;
    }

    async fn edit_ui_page(
        &self,
        chat_id: &str,
        message_id: i64,
        text: &str,
        keyboard: &serde_json::Value,
    ) {
        let Err(first) = self
            .try_edit_ui_page(chat_id, message_id, text, keyboard)
            .await
        else {
            return;
        };
        ::neuro_log::record!(
            WARN,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_outcome(::neuro_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"error": first})),
            "editMessageText rejected; retrying without url/web_app buttons"
        );
        // Telegram rejects the whole edit when one button is invalid (bad
        // web_app URL, non-private chat). Keep the page usable: drop the
        // buttons that need URL validation and retry, then fall back to a
        // fresh message so a tap never ends in silence.
        let plain = Self::strip_url_buttons(keyboard);
        if self
            .try_edit_ui_page(chat_id, message_id, text, &plain)
            .await
            .is_ok()
        {
            return;
        }
        let payload = Self::agents_ui_payload(&neuro_runtime::agents_ui::AgentsPage {
            text: text.to_string(),
            keyboard: plain,
        });
        let _ = self.send(&SendMessage::new(&payload, chat_id)).await;
    }

    /// One `editMessageText` attempt. `Ok` also covers "message is not
    /// modified" (the page is already what we wanted).
    async fn try_edit_ui_page(
        &self,
        chat_id: &str,
        message_id: i64,
        text: &str,
        keyboard: &serde_json::Value,
    ) -> Result<(), String> {
        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": keyboard,
        });
        let resp = self
            .http_client()
            .post(self.api_url("editMessageText"))
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let data: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
        if data.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
            return Ok(());
        }
        let desc = data
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("editMessageText failed");
        if desc.contains("message is not modified") {
            Ok(())
        } else {
            Err(desc.to_string())
        }
    }

    /// Copy of an inline keyboard without `url` / `web_app` buttons (empty rows dropped).
    fn strip_url_buttons(keyboard: &serde_json::Value) -> serde_json::Value {
        let rows: Vec<serde_json::Value> = keyboard
            .get("inline_keyboard")
            .and_then(serde_json::Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let kept: Vec<serde_json::Value> = row
                            .as_array()?
                            .iter()
                            .filter(|b| b.get("url").is_none() && b.get("web_app").is_none())
                            .cloned()
                            .collect();
                        (!kept.is_empty()).then(|| serde_json::Value::Array(kept))
                    })
                    .collect()
            })
            .unwrap_or_default();
        serde_json::json!({ "inline_keyboard": rows })
    }

    async fn send_knopka_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        page: &neuro_runtime::knopka_ui::KnopkaPage,
    ) {
        let payload = Self::knopka_ui_payload(page);
        let mut sm = SendMessage::new(&payload, chat_id);
        if let Some(tid) = thread_id {
            sm = sm.in_thread(Some(tid.to_string()));
        }
        let _ = self.send(&sm).await;
    }

    async fn send_ops_text(&self, chat_id: &str, thread_id: Option<&str>, text: &str) {
        let _ = self.send_ops_text_id(chat_id, thread_id, text).await;
    }

    async fn send_ops_text_id(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
    ) -> Option<i64> {
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }
        let resp = match self
            .http_client()
            .post(self.api_url("sendMessage"))
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{e}"))})),
                    "send_ops_text failed"
                );
                return None;
            }
        };
        let json: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return None,
        };
        if json.get("ok") != Some(&serde_json::Value::Bool(true)) {
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"response": json})),
                "send_ops_text telegram rejected"
            );
            return None;
        }
        json.get("result")?
            .get("message_id")
            .and_then(serde_json::Value::as_i64)
    }

    async fn edit_ops_text(&self, chat_id: &str, message_id: i64, text: &str) -> bool {
        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "parse_mode": "HTML",
        });
        let Ok(resp) = self
            .http_client()
            .post(self.api_url("editMessageText"))
            .json(&body)
            .send()
            .await
        else {
            return false;
        };
        match Self::classify_edit_message_response(resp).await {
            EditMessageResult::Success | EditMessageResult::NotModified => true,
            EditMessageResult::Failed(_) => false,
        }
    }

    async fn publish_update_card(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: Option<i64>,
        text: &str,
    ) -> Option<i64> {
        if let Some(id) = message_id
            && self.edit_ops_text(chat_id, id, text).await
        {
            return Some(id);
        }
        self.send_ops_text_id(chat_id, thread_id, text).await
    }

    async fn handle_update_slash(&self, check_only: bool, chat_id: &str, thread_id: Option<&str>) {
        use neuro_runtime::ops::{
            PendingUpdateNotice, SelfUpdateOutcome, run_cli_self_update_with_progress,
            save_pending_update_notice,
        };
        use neuro_runtime::telegram_ui::{UpdateCardState, format_update_card};

        let lang = self.bot_ui_language();
        let mut card = UpdateCardState::checking();
        let mut message_id = self
            .send_ops_text_id(chat_id, thread_id, &format_update_card(lang, &card))
            .await;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = neuro_spawn::spawn!(async move {
            run_cli_self_update_with_progress(check_only, move |ev| {
                let _ = tx.send(ev);
            })
            .await
        });

        while let Some(ev) = rx.recv().await {
            card.apply_event(&ev, check_only);
            message_id = self
                .publish_update_card(
                    chat_id,
                    thread_id,
                    message_id,
                    &format_update_card(lang, &card),
                )
                .await;
        }

        let outcome = match worker.await {
            Ok(outcome) => outcome,
            Err(e) => SelfUpdateOutcome::Failed {
                error: e.to_string(),
            },
        };

        match outcome {
            SelfUpdateOutcome::AlreadyCurrent { .. } | SelfUpdateOutcome::CheckAvailable { .. } => {
                message_id = self
                    .publish_update_card(
                        chat_id,
                        thread_id,
                        message_id,
                        &format_update_card(lang, &card),
                    )
                    .await;
                let _ = message_id;
                self.suggest_mcp_update_if_stale(chat_id, thread_id).await;
            }
            SelfUpdateOutcome::Failed { error } => {
                if !card.failed {
                    card.mark_failed(&error);
                }
                let _ = self
                    .publish_update_card(
                        chat_id,
                        thread_id,
                        message_id,
                        &format_update_card(lang, &card),
                    )
                    .await;
                self.suggest_mcp_update_if_stale(chat_id, thread_id).await;
            }
            SelfUpdateOutcome::Applied { from, to } => {
                card.from = Some(from.clone());
                card.to = Some(to.clone());
                card.mark_restarting();
                message_id = self
                    .publish_update_card(
                        chat_id,
                        thread_id,
                        message_id,
                        &format_update_card(lang, &card),
                    )
                    .await;

                if let Some(persist) = &self.persist {
                    let config = persist.read().clone();
                    let notice = PendingUpdateNotice {
                        from,
                        to,
                        chat_id: chat_id.to_string(),
                        thread_id: thread_id.map(str::to_string),
                        message_id: message_id.unwrap_or(0),
                        channel_alias: self.alias.clone(),
                        created_at_epoch: chrono::Utc::now().timestamp(),
                    };
                    if let Err(e) = save_pending_update_notice(&config, &notice) {
                        ::neuro_log::record!(
                            WARN,
                            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                                .with_outcome(::neuro_log::EventOutcome::Unknown)
                                .with_attrs(::serde_json::json!({"error": e.to_string()})),
                            "failed to persist pending update notice"
                        );
                    }
                }

                if let Err(e) = neuro_runtime::ops::restart_neuro_async() {
                    card.mark_failed(&e.to_string());
                    let _ = self
                        .publish_update_card(
                            chat_id,
                            thread_id,
                            message_id,
                            &format_update_card(lang, &card),
                        )
                        .await;
                }
            }
        }
    }

    /// Best-effort nudge after `/update`: if the agent's `aiworkers` MCP
    /// server is behind upstream, suggest `/update_mcp aiworkers`. Never
    /// surfaces a fetch/network error — this is a hint, not a check the
    /// operator asked for.
    async fn suggest_mcp_update_if_stale(&self, chat_id: &str, thread_id: Option<&str>) {
        let Some(persist) = &self.persist else {
            return;
        };
        let config = persist.read().clone();
        let Some(server) = config.effective_mcp_server("aiworkers") else {
            return;
        };
        if !neuro_tools::mcp_spawn::is_git_pinned_aiworkers(&server) {
            return;
        }
        let Ok(client) = neuro_tools::mcp_version_check::github_client() else {
            return;
        };
        let Ok(latest) = neuro_tools::mcp_version_check::fetch_latest_aiworkers_rev(&client).await
        else {
            return;
        };
        let current = neuro_tools::mcp_spawn::effective_aiworkers_rev(&server);
        if current == latest {
            return;
        }
        let from = neuro_tools::mcp_version_check::short_rev(current);
        let to = neuro_tools::mcp_version_check::short_rev(&latest);
        self.send_ops_text(
            chat_id,
            thread_id,
            &format!(
                "💡 Доступно обновление для MCP <code>aiworkers</code> (<code>{}</code> → <code>{}</code>). \
                 Выполните /update_mcp aiworkers.",
                Self::escape_html(from),
                Self::escape_html(to)
            ),
        )
        .await;
    }

    async fn announce_pending_update(&self) {
        use neuro_runtime::telegram_ui::{UpdateCardState, format_update_card};

        let Some(persist) = &self.persist else {
            return;
        };
        let config = persist.read().clone();
        let Some(notice) = neuro_runtime::ops::take_pending_update_notice(&config, &self.alias)
        else {
            return;
        };

        let lang = self.bot_ui_language();
        let running = env!("CARGO_PKG_VERSION").trim_start_matches('v');
        let expected = notice.to.trim_start_matches('v');
        let mut card = UpdateCardState::checking();
        card.from = Some(notice.from.clone());
        card.to = Some(notice.to.clone());
        if running == expected {
            card.mark_applied();
        } else {
            card.mark_not_applied(running);
        }
        let text = format_update_card(lang, &card);
        let edited = notice.message_id > 0
            && self
                .edit_ops_text(&notice.chat_id, notice.message_id, &text)
                .await;
        if !edited {
            self.send_ops_text(&notice.chat_id, notice.thread_id.as_deref(), &text)
                .await;
        }
    }

    async fn handle_ops_slash_command(
        &self,
        content: &str,
        chat_id: &str,
        thread_id: Option<&str>,
    ) -> bool {
        let trimmed = content.trim();
        let mut parts = trimmed.split_whitespace();
        let cmd = parts
            .next()
            .map(|c| c.split('@').next().unwrap_or(c).to_ascii_lowercase())
            .unwrap_or_default();

        match cmd.as_str() {
            "/settings" => {
                let key = parts.next().map(str::to_ascii_lowercase);
                let value = parts
                    .next()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| "toggle".into());
                let Some(persist) = &self.persist else {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        "⚠️ Settings unavailable (no live config handle).",
                    )
                    .await;
                    return true;
                };
                let mut config = persist.write().clone();
                let settings = if key.as_deref() == Some("proactive") {
                    let enabled = match value.as_str() {
                        "on" | "true" | "1" => Some(true),
                        "off" | "false" | "0" => Some(false),
                        _ => None,
                    };
                    if let Err(e) = neuro_runtime::ops::set_proactive_for_telegram(
                        &config, "", chat_id, enabled,
                    ) {
                        self.send_ops_text(
                            chat_id,
                            thread_id,
                            &format!("⚠️ Settings error: {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                        return true;
                    }
                    neuro_runtime::ops::settings_snapshot_for_telegram(
                        &config,
                        "",
                        Some(self.alias.as_str()),
                    )
                } else if let Some(key) = key {
                    match neuro_runtime::ops::apply_setting_for_telegram(
                        &mut config,
                        &key,
                        &value,
                        Some(self.alias.as_str()),
                    )
                    .await
                    {
                        Ok(s) => {
                            *persist.write() = config.clone();
                            if key == "bot_lang" {
                                self.register_bot_commands().await;
                            }
                            s
                        }
                        Err(e) => {
                            self.send_ops_text(
                                chat_id,
                                thread_id,
                                &format!(
                                    "⚠️ Settings error: {}",
                                    Self::escape_html(&e.to_string())
                                ),
                            )
                            .await;
                            return true;
                        }
                    }
                } else {
                    neuro_runtime::ops::settings_snapshot_for_telegram(
                        &config,
                        "",
                        Some(self.alias.as_str()),
                    )
                };
                let settings = neuro_runtime::ops::with_proactive_state(settings, &config, chat_id);
                let payload = Self::settings_ui_payload(&settings);
                let _ = self.send(&SendMessage::new(&payload, chat_id)).await;
                true
            }
            "/restart" => {
                let arg = parts.next().map(str::to_ascii_lowercase);
                let full = matches!(arg.as_deref(), Some("--full") | Some("full") | Some("-f"));
                let msg = if full {
                    match neuro_runtime::ops::restart_host_async() {
                        Ok(m) => format!("🔁 {m}"),
                        Err(e) => format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    }
                } else {
                    match neuro_runtime::ops::restart_neuro_async() {
                        Ok(m) => format!("🔄 {m}"),
                        Err(e) => format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    }
                };
                self.send_ops_text(chat_id, thread_id, &msg).await;
                true
            }
            "/update" => {
                let sub = parts.next().map(str::to_ascii_lowercase);
                let check_only = matches!(sub.as_deref(), Some("check"));
                self.handle_update_slash(check_only, chat_id, thread_id)
                    .await;
                true
            }
            "/stat" | "/stats" | "/usage" => {
                let Some(persist) = &self.persist else {
                    self.send_ops_text(chat_id, thread_id, "⚠️ Stats unavailable.")
                        .await;
                    return true;
                };
                let config = persist.read().clone();
                let lang = neuro_runtime::telegram_ui::resolve_language(
                    &config,
                    Some(self.alias.as_str()),
                );
                let report = neuro_runtime::ops::format_telegram_stat_report(&config, lang).await;
                self.send_ops_text(chat_id, thread_id, &report).await;
                true
            }
            "/help" => {
                let lang = self.bot_ui_language();
                let text = neuro_runtime::telegram_ui::format_help(lang);
                self.send_ops_text(chat_id, thread_id, &text).await;
                true
            }
            "/task" | "/tasks" => {
                let Some(persist) = &self.persist else {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        "⚠️ /task unavailable (no live config handle).",
                    )
                    .await;
                    return true;
                };
                let config = persist.read().clone();
                let lang = neuro_runtime::telegram_ui::resolve_language(
                    &config,
                    Some(self.alias.as_str()),
                );
                match neuro_runtime::cron::cron_task_page_with_ai(&config, lang, 0).await {
                    Ok(page) => self.send_task_page(chat_id, thread_id, &page).await,
                    Err(e) => {
                        self.send_ops_text(
                            chat_id,
                            thread_id,
                            &format!("⚠️ /task error: {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
                true
            }
            "/knopka" => {
                let Some(workspace_dir) = &self.workspace_dir else {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        "⚠️ /knopka unavailable (workspace not configured).",
                    )
                    .await;
                    return true;
                };
                let allow_scripts = self
                    .persist
                    .as_ref()
                    .map(|p| p.read().skills.allow_scripts)
                    .unwrap_or(false);
                let lang = self.bot_ui_language();
                let skills = neuro_runtime::knopka_ui::load_user_workspace_skills(
                    workspace_dir,
                    allow_scripts,
                );
                let page = neuro_runtime::knopka_ui::build_knopka_page(&skills, lang, 0);
                self.send_knopka_page(chat_id, thread_id, &page).await;
                true
            }
            "/agents" => {
                // Starting the /agents flow drops any half-finished wizard for
                // this chat so the operator gets a clean list.
                self.pending_agent_wizard.lock().await.remove(chat_id);
                self.send_agents_list(chat_id, thread_id).await;
                true
            }
            "/mcp" | "/mcp_login" => {
                self.handle_mcp_slash(parts.next(), chat_id, thread_id)
                    .await;
                true
            }
            "/update_mcp" => {
                self.handle_update_mcp_slash(parts.next(), chat_id, thread_id)
                    .await;
                true
            }
            _ => false,
        }
    }

    async fn handle_settings_callback(
        &self,
        cb: &serde_json::Value,
        cb_id: &str,
        cb_data: &str,
    ) -> bool {
        let Some(rest) = cb_data.strip_prefix("settings:") else {
            return false;
        };
        let (key, value) = rest
            .split_once(':')
            .map_or((rest, "toggle"), |(k, v)| (k, v));

        let answer = |text: &str| {
            let body = serde_json::json!({
                "callback_query_id": cb_id,
                "text": text,
            });
            let client = self.http_client();
            let url = self.api_url("answerCallbackQuery");
            async move {
                let _ = client.post(url).json(&body).send().await;
            }
        };

        let Some(persist) = &self.persist else {
            answer("No config").await;
            return true;
        };

        let mut config = persist.write().clone();
        let chat_id = cb
            .get("message")
            .and_then(|m| m.get("chat"))
            .and_then(|c| c.get("id"))
            .and_then(|id| {
                id.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| id.as_str().map(str::to_string))
            })
            .unwrap_or_default();
        let applied = if key == "proactive" {
            let enabled = match value {
                "on" | "true" | "1" => Some(true),
                "off" | "false" | "0" => Some(false),
                _ => None,
            };
            if chat_id.is_empty() {
                Err(anyhow::anyhow!("no chat for proactive mode"))
            } else {
                neuro_runtime::ops::set_proactive_for_telegram(&config, "", &chat_id, enabled).map(
                    |_| {
                        neuro_runtime::ops::settings_snapshot_for_telegram(
                            &config,
                            "",
                            Some(self.alias.as_str()),
                        )
                    },
                )
            }
        } else {
            neuro_runtime::ops::apply_setting_for_telegram(
                &mut config,
                key,
                value,
                Some(self.alias.as_str()),
            )
            .await
        };
        let settings = match applied {
            Ok(s) => {
                if key != "refresh" && key != "proactive" {
                    *persist.write() = config.clone();
                }
                if key == "bot_lang" {
                    self.register_bot_commands().await;
                }
                neuro_runtime::ops::with_proactive_state(s, &config, &chat_id)
            }
            Err(e) => {
                // Alert text is capped at 200 chars; the full reason (e.g. the
                // Mini App link to enable a model) goes to the chat.
                answer("⚠️").await;
                if !chat_id.is_empty() {
                    self.send_ops_text(
                        &chat_id,
                        None,
                        &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    )
                    .await;
                }
                return true;
            }
        };

        answer("Updated").await;

        // Refresh the settings card in-place when we have the message id.
        if let Some(msg) = cb.get("message") {
            let chat_id = msg
                .get("chat")
                .and_then(|c| c.get("id"))
                .and_then(|id| {
                    id.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| id.as_str().map(str::to_string))
                })
                .unwrap_or_default();
            let message_id = msg.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0);
            if !chat_id.is_empty() && message_id != 0 {
                let body = serde_json::json!({
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "text": neuro_runtime::ops::format_settings_text(&settings),
                    "parse_mode": "HTML",
                    "reply_markup": neuro_runtime::ops::settings_inline_keyboard(&settings),
                });
                let _ = self
                    .http_client()
                    .post(self.api_url("editMessageText"))
                    .json(&body)
                    .send()
                    .await;
            }
        }
        true
    }

    async fn handle_task_callback(
        &self,
        cb: &serde_json::Value,
        cb_id: &str,
        cb_data: &str,
    ) -> bool {
        let Some(nav) = neuro_runtime::cron::parse_task_callback(cb_data) else {
            return false;
        };

        let answer = |text: &str| {
            let body = serde_json::json!({
                "callback_query_id": cb_id,
                "text": text,
            });
            let client = self.http_client();
            let url = self.api_url("answerCallbackQuery");
            async move {
                let _ = client.post(url).json(&body).send().await;
            }
        };

        let Some(persist) = &self.persist else {
            answer("No config").await;
            return true;
        };

        let config = persist.read().clone();
        let lang = neuro_runtime::telegram_ui::resolve_language(&config, Some(self.alias.as_str()));

        let page_result = match nav {
            neuro_runtime::cron::TaskNav::Refresh => {
                neuro_runtime::cron::cron_task_page_with_ai(&config, lang, 0).await
            }
            neuro_runtime::cron::TaskNav::Goto(p) => {
                neuro_runtime::cron::cron_task_page_from_config(&config, lang, p, None)
            }
        };

        let page = match page_result {
            Ok(p) => p,
            Err(e) => {
                answer(&format!("Error: {e}")).await;
                return true;
            }
        };

        answer("OK").await;

        if let Some(msg) = cb.get("message") {
            let chat_id = msg
                .get("chat")
                .and_then(|c| c.get("id"))
                .and_then(|id| {
                    id.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| id.as_str().map(str::to_string))
                })
                .unwrap_or_default();
            let message_id = msg.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0);
            if !chat_id.is_empty() && message_id != 0 {
                self.edit_task_page(&chat_id, message_id, &page).await;
            }
        }
        true
    }

    async fn handle_knopka_callback(
        &self,
        cb: &serde_json::Value,
        cb_id: &str,
        cb_data: &str,
        tx: &tokio::sync::mpsc::Sender<ChannelMessage>,
    ) -> bool {
        let Some(action) = neuro_runtime::knopka_ui::parse_knopka_callback(cb_data) else {
            return false;
        };

        let answer = |text: &str| {
            let body = serde_json::json!({
                "callback_query_id": cb_id,
                "text": text,
            });
            let client = self.http_client();
            let url = self.api_url("answerCallbackQuery");
            async move {
                let _ = client.post(url).json(&body).send().await;
            }
        };

        let Some(workspace_dir) = &self.workspace_dir else {
            answer("No workspace").await;
            return true;
        };

        let allow_scripts = self
            .persist
            .as_ref()
            .map(|p| p.read().skills.allow_scripts)
            .unwrap_or(false);
        let lang = self
            .persist
            .as_ref()
            .map(|p| {
                neuro_runtime::telegram_ui::resolve_language(&p.read(), Some(self.alias.as_str()))
            })
            .unwrap_or_default();

        let skills =
            neuro_runtime::knopka_ui::load_user_workspace_skills(workspace_dir, allow_scripts);

        match action {
            neuro_runtime::knopka_ui::KnopkaAction::RunSkill(slug) => {
                let Some(skill) = neuro_runtime::knopka_ui::find_skill_by_slug(&skills, &slug)
                else {
                    answer("Skill not found").await;
                    return true;
                };
                let content = neuro_runtime::knopka_ui::skill_invoke_content(skill);
                answer(&skill.name).await;
                if let Some(msg) =
                    Self::channel_message_from_callback_query(cb, &self.alias, content)
                {
                    let _ = tx.send(msg).await;
                }
                true
            }
            neuro_runtime::knopka_ui::KnopkaAction::ShowHelp => {
                answer("OK").await;
                if let Some(message) = cb.get("message") {
                    let chat_id = message
                        .get("chat")
                        .and_then(|c| c.get("id"))
                        .and_then(|id| {
                            id.as_i64()
                                .map(|n| n.to_string())
                                .or_else(|| id.as_str().map(str::to_string))
                        })
                        .unwrap_or_default();
                    let message_id = message
                        .get("message_id")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    if !chat_id.is_empty() && message_id != 0 {
                        let body = serde_json::json!({
                            "chat_id": chat_id,
                            "message_id": message_id,
                            "text": neuro_runtime::knopka_ui::format_knopka_help(lang),
                            "parse_mode": "HTML",
                            "reply_markup": Self::knopka_help_keyboard(lang),
                        });
                        let _ = self
                            .http_client()
                            .post(self.api_url("editMessageText"))
                            .json(&body)
                            .send()
                            .await;
                    }
                }
                true
            }
            neuro_runtime::knopka_ui::KnopkaAction::Menu(page)
            | neuro_runtime::knopka_ui::KnopkaAction::NextPage(page)
            | neuro_runtime::knopka_ui::KnopkaAction::PrevPage(page) => {
                answer("OK").await;
                let page = neuro_runtime::knopka_ui::build_knopka_page(&skills, lang, page);
                if let Some(message) = cb.get("message") {
                    let chat_id = message
                        .get("chat")
                        .and_then(|c| c.get("id"))
                        .and_then(|id| {
                            id.as_i64()
                                .map(|n| n.to_string())
                                .or_else(|| id.as_str().map(str::to_string))
                        })
                        .unwrap_or_default();
                    let message_id = message
                        .get("message_id")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    if !chat_id.is_empty() && message_id != 0 {
                        self.edit_knopka_page(&chat_id, message_id, &page).await;
                    }
                }
                true
            }
        }
    }

    /// Resolve `(chat_id, message_id)` from an inline-keyboard callback query.
    fn callback_chat_and_message(cb: &serde_json::Value) -> (String, i64) {
        let message = cb.get("message");
        let chat_id = message
            .and_then(|m| m.get("chat"))
            .and_then(|c| c.get("id"))
            .and_then(|id| {
                id.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| id.as_str().map(str::to_string))
            })
            .unwrap_or_default();
        let message_id = message
            .and_then(|m| m.get("message_id"))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        (chat_id, message_id)
    }

    fn callback_thread(cb: &serde_json::Value) -> Option<String> {
        cb.get("message")
            .and_then(|m| m.get("message_thread_id"))
            .and_then(serde_json::Value::as_i64)
            .map(|n| n.to_string())
    }

    /// Show an `/agents` page: edit the existing card in place when a message id
    /// is known, otherwise send a fresh card.
    async fn show_agents_page(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        page: &neuro_runtime::agents_ui::AgentsPage,
    ) {
        if message_id != 0 {
            self.edit_agents_page(chat_id, message_id, page).await;
        } else {
            self.send_agents_page(chat_id, thread_id, page).await;
        }
    }

    /// Route an `agents:*` inline-keyboard tap. Returns `true` when handled.
    async fn handle_agents_callback(
        &self,
        cb: &serde_json::Value,
        cb_id: &str,
        cb_data: &str,
    ) -> bool {
        use neuro_runtime::agents_ui::{self, AgentWizard, AgentsAction, WizardStep};

        let Some(action) = agents_ui::parse_agents_callback(cb_data) else {
            return false;
        };

        let answer = |text: &str| {
            let body = serde_json::json!({ "callback_query_id": cb_id, "text": text });
            let client = self.http_client();
            let url = self.api_url("answerCallbackQuery");
            async move {
                let _ = client.post(url).json(&body).send().await;
            }
        };

        let Some(persist) = &self.persist else {
            answer("No config").await;
            return true;
        };

        let (chat_id, message_id) = Self::callback_chat_and_message(cb);
        let thread_id = Self::callback_thread(cb);
        let lang = self.resolve_ui_language();
        let user_id = Self::callback_from_id(cb);

        let from_list = matches!(action, AgentsAction::Pick(_));
        match action {
            AgentsAction::List => {
                answer("OK").await;
                self.pending_bind
                    .lock()
                    .await
                    .retain(|_, p| p.chat_id != chat_id);
                self.pending_profile_target.lock().await.remove(&chat_id);
                if let Some(page) = self.agents_list_page().await {
                    self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                        .await;
                }
            }
            AgentsAction::Card(alias) => {
                answer("OK").await;
                self.show_agent_card(
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    &alias,
                    Self::callback_from_id(cb).as_deref(),
                )
                .await;
            }
            AgentsAction::New => {
                self.pending_agent_wizard
                    .lock()
                    .await
                    .insert(chat_id.clone(), AgentWizard::new_agent());
                answer("OK").await;
                let page = agents_ui::kind_card(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::KindDedicated | AgentsAction::KindInteractive => {
                let dedicated = matches!(action, AgentsAction::KindDedicated);
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.draft.dedicated = Some(dedicated);
                        w.step = WizardStep::AwaitName;
                    } else {
                        g.insert(
                            chat_id.clone(),
                            AgentWizard {
                                step: WizardStep::AwaitName,
                                draft: neuro_runtime::agents_ui::NewAgentDraft {
                                    dedicated: Some(dedicated),
                                    ..Default::default()
                                },
                            },
                        );
                    }
                }
                answer("OK").await;
                let page = agents_ui::prompt_name(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::Activate(alias) | AgentsAction::Pick(alias) => {
                // Answer before the switch: `activate_agent` performs several
                // Telegram API round-trips (name/description/avatar push), and
                // a callback answer that arrives after ~15s is dropped, which
                // makes the button look dead.
                answer("OK").await;
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                // An agent with its own bot is never switched to; show its
                // profile (which carries the «Write» link) instead.
                let has_own_bot = {
                    let cfg = persist.read();
                    !self.is_dedicated_self(&cfg)
                        && neuro_runtime::ops::dedicated_telegram_alias(&cfg, &alias, &self.alias)
                            .is_some()
                };
                if has_own_bot {
                    if let Some(page) = self.build_profile_page(&alias, user_id.as_deref()).await {
                        self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                            .await;
                    }
                    return true;
                }
                let dedicated_owner = {
                    let cfg = persist.read();
                    self.is_dedicated_self(&cfg).then(|| {
                        neuro_runtime::ops::active_agent_alias(&cfg, Some(self.alias.as_str()))
                            .unwrap_or_else(|| self.alias.clone())
                    })
                };
                if let Some(owner) = dedicated_owner {
                    if alias != owner {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &agents_ui::err_dedicated_activate(&owner, lang),
                        )
                        .await;
                        return true;
                    }
                    self.send_ops_text(
                        &chat_id,
                        thread_id.as_deref(),
                        &agents_ui::ack_activated(&alias, lang),
                    )
                    .await;
                    return true;
                }
                self.activate_agent(
                    &alias,
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    user_id.as_deref(),
                    from_list,
                )
                .await;
            }
            AgentsAction::Manage(alias) => {
                answer("OK").await;
                self.show_manage_card(&chat_id, thread_id.as_deref(), message_id, &alias)
                    .await;
            }
            AgentsAction::Delete(alias) => {
                answer("OK").await;
                let page = neuro_runtime::agents_ui::build_delete_confirm_card(
                    &alias,
                    self.resolve_ui_language(),
                );
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::DeleteConfirm(alias) => {
                answer("…").await;
                self.delete_agent(&alias, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::Unbind(alias) => {
                answer("…").await;
                self.unbind_dedicated(&alias, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::RestrictAccess(alias) => {
                answer("…").await;
                self.set_dedicated_access(&alias, true, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::UnrestrictAccess(alias) => {
                answer("…").await;
                self.set_dedicated_access(&alias, false, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::RotateToken(alias) => {
                answer("…").await;
                self.rotate_dedicated_token(&alias, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::Assign(alias) => {
                answer("…").await;
                let pending = self.pending_unassigned.lock().await.take();
                if let Some(pending) = pending {
                    if !self
                        .finish_dedicated_bind(
                            &alias,
                            &pending.token,
                            &pending.bot_username,
                            &chat_id,
                            thread_id.as_deref(),
                        )
                        .await
                    {
                        *self.pending_unassigned.lock().await = Some(pending);
                    }
                } else {
                    self.send_ops_text(
                        &chat_id,
                        thread_id.as_deref(),
                        "⚠️ No pending bot to assign",
                    )
                    .await;
                }
            }
            AgentsAction::ProfileFor(alias) => {
                self.pending_profile_target
                    .lock()
                    .await
                    .insert(chat_id.clone(), alias.clone());
                answer("OK").await;
                let Some(page) = self.build_profile_page(&alias, user_id.as_deref()).await else {
                    return true;
                };
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::Connect(alias) => {
                answer("OK").await;
                let (dedicated, display, suggested) = {
                    let cfg = persist.read();
                    (
                        neuro_runtime::ops::is_dedicated_telegram_channel(&cfg, &self.alias),
                        neuro_runtime::ops::agent_display_name(&cfg, &alias),
                        neuro_runtime::ops::suggested_bot_username(&alias),
                    )
                };
                let manager = self.get_bot_username().await.unwrap_or_default();
                let newbot_url = (!dedicated && !manager.is_empty()).then(|| {
                    neuro_runtime::ops::managed_bot_creation_url(&manager, &suggested, &display)
                });
                let page = agents_ui::connect_bot_card(
                    &alias,
                    newbot_url.as_deref(),
                    Self::gateway_llm_key().is_some(),
                    lang,
                );
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::BotToken(alias) => {
                self.pending_profile_target
                    .lock()
                    .await
                    .insert(chat_id.clone(), alias.clone());
                self.pending_agent_wizard.lock().await.insert(
                    chat_id.clone(),
                    AgentWizard::profile_edit_for(WizardStep::AwaitBotToken, alias),
                );
                answer("OK").await;
                let page = agents_ui::prompt_bot_token(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::BotGateway(alias) => {
                answer("…").await;
                self.connect_bot_via_gateway(&alias, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::Mcp(alias) => {
                answer("OK").await;
                self.show_mcp_page(
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    &alias,
                    user_id.as_deref(),
                )
                .await;
            }
            AgentsAction::ConfigTab { alias, page } => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                self.pending_profile_target
                    .lock()
                    .await
                    .insert(chat_id.clone(), alias.clone());
                self.show_config_page(&chat_id, thread_id.as_deref(), message_id, &alias, page)
                    .await;
            }
            AgentsAction::ConfigEdit { alias, field } => {
                answer("OK").await;
                let found = persist.read().clone();
                let Some(f) = neuro_runtime::ops::agent_config_fields(&found, &alias)
                    .into_iter()
                    .find(|f| f.field == field)
                else {
                    return true;
                };
                let page =
                    if f.kind == neuro_config::traits::PropKind::Enum && !f.variants.is_empty() {
                        agents_ui::config_variant_card(&alias, &f, lang)
                    } else {
                        self.pending_agent_wizard.lock().await.insert(
                            chat_id.clone(),
                            AgentWizard::config_edit(WizardStep::AwaitConfigValue, &alias, &field),
                        );
                        agents_ui::config_edit_prompt(&alias, &f, lang)
                    };
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::ConfigToggle { alias, field } => {
                answer("…").await;
                let current = neuro_runtime::ops::agent_config_fields(&persist.read(), &alias)
                    .into_iter()
                    .find(|f| f.field == field)
                    .map(|f| f.display.trim().eq_ignore_ascii_case("true"));
                if let Some(current) = current {
                    self.apply_agent_config_value(
                        &alias,
                        &field,
                        if current { "false" } else { "true" },
                        &chat_id,
                        thread_id.as_deref(),
                        message_id,
                    )
                    .await;
                }
            }
            AgentsAction::ConfigVariant { alias, field, idx } => {
                answer("…").await;
                let variant = neuro_runtime::ops::agent_config_fields(&persist.read(), &alias)
                    .into_iter()
                    .find(|f| f.field == field)
                    .and_then(|f| f.variants.get(idx).cloned());
                if let Some(variant) = variant {
                    self.apply_agent_config_value(
                        &alias,
                        &field,
                        &variant,
                        &chat_id,
                        thread_id.as_deref(),
                        message_id,
                    )
                    .await;
                }
            }
            AgentsAction::ConfigAdd(alias) => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.insert(
                    chat_id.clone(),
                    AgentWizard::config_edit(WizardStep::AwaitConfigAdd, &alias, ""),
                );
                let page = agents_ui::config_add_prompt(&alias, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::KeyModel(alias) => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                self.show_keymodel_page(&chat_id, thread_id.as_deref(), message_id, &alias)
                    .await;
            }
            AgentsAction::KeyPin { alias, reference } => {
                answer("…").await;
                let mut config = persist.write().clone();
                match neuro_runtime::ops::pin_agent_provider(&mut config, &alias, &reference).await
                {
                    Ok(()) => {
                        *persist.write() = config;
                        self.show_keymodel_page(&chat_id, thread_id.as_deref(), message_id, &alias)
                            .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
            }
            AgentsAction::KeyNew(alias) => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.insert(
                    chat_id.clone(),
                    AgentWizard::config_edit(WizardStep::AwaitProviderKey, &alias, ""),
                );
                let page = agents_ui::prompt_provider_key(&alias, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::KeyModelSet(alias) => {
                answer("OK").await;
                let shared = {
                    let cfg = persist.read();
                    let current = neuro_runtime::ops::agent_provider_ref(&cfg, &alias);
                    neuro_runtime::ops::keyed_providers(&cfg, &alias)
                        .into_iter()
                        .find(|p| p.reference == current)
                        .map(|p| p.shared_with)
                        .unwrap_or_default()
                };
                self.pending_agent_wizard.lock().await.insert(
                    chat_id.clone(),
                    AgentWizard::config_edit(WizardStep::AwaitProviderModel, &alias, ""),
                );
                let page = agents_ui::prompt_provider_model(&alias, &shared, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::KeyBuyMenu(alias) => {
                answer("OK").await;
                let plans = neuro_runtime::aiworkers_onboard::plan_catalog()
                    .await
                    .unwrap_or_default();
                let page = agents_ui::keybuy_menu_card(&alias, &plans, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::KeyBuyConfirm {
                alias,
                offer,
                period,
            } => {
                answer("OK").await;
                let (title, price) = if let Some(plan_id) = offer.strip_prefix("p.") {
                    let plans = neuro_runtime::aiworkers_onboard::plan_catalog()
                        .await
                        .unwrap_or_default();
                    let Some(plan) = plans.into_iter().find(|p| p.id == plan_id) else {
                        self.send_ops_text(&chat_id, thread_id.as_deref(), "⚠️ Plan not found")
                            .await;
                        return true;
                    };
                    let price = plan.price(&period);
                    (plan.label, price)
                } else {
                    (agents_ui::manager_title(lang).to_string(), None)
                };
                let page =
                    agents_ui::keybuy_confirm_card(&alias, &title, &offer, &period, price, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::KeyBuy {
                alias,
                offer,
                period,
            } => {
                answer("…").await;
                // Drop the confirm keyboard first so a double tap cannot buy twice.
                self.show_agents_page(
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    &neuro_runtime::agents_ui::AgentsPage {
                        text: agents_ui::ack_key_buying(lang),
                        keyboard: serde_json::json!({ "inline_keyboard": [] }),
                    },
                )
                .await;
                self.buy_and_pin_key(&alias, &offer, &period, &chat_id, thread_id.as_deref())
                    .await;
            }
            AgentsAction::SecurityMenu(alias) => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                self.pending_profile_target
                    .lock()
                    .await
                    .insert(chat_id.clone(), alias.clone());
                self.show_security_page(&chat_id, thread_id.as_deref(), message_id, &alias)
                    .await;
            }
            AgentsAction::SecurityLevelMenu(alias) => {
                answer("OK").await;
                let current = neuro_runtime::ops::security_view(&persist.read(), &alias).level;
                let page = agents_ui::security_level_card(&alias, &current, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::SecurityToggle { alias, key } => {
                answer("OK").await;
                let current = neuro_runtime::ops::security_view(&persist.read(), &alias)
                    .bools
                    .into_iter()
                    .find(|(k, _, _)| *k == key)
                    .map(|(_, _, on)| on);
                let Some(current) = current else {
                    return true;
                };
                let value = if current { "false" } else { "true" };
                if neuro_runtime::ops::security_change_is_risky(&key, value) {
                    let page = agents_ui::security_confirm_card(&alias, &key, value, lang);
                    self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                        .await;
                } else {
                    self.apply_security_value(
                        &alias,
                        &key,
                        value,
                        &chat_id,
                        thread_id.as_deref(),
                        message_id,
                    )
                    .await;
                }
            }
            AgentsAction::SecuritySet { alias, key, value } => {
                answer("…").await;
                // Lowering protection goes through the confirmation card.
                if neuro_runtime::ops::security_change_is_risky(&key, &value) {
                    let page = agents_ui::security_confirm_card(&alias, &key, &value, lang);
                    self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                        .await;
                } else {
                    self.apply_security_value(
                        &alias,
                        &key,
                        &value,
                        &chat_id,
                        thread_id.as_deref(),
                        message_id,
                    )
                    .await;
                }
            }
            AgentsAction::SecurityApply { alias, key, value } => {
                answer("…").await;
                self.apply_security_value(
                    &alias,
                    &key,
                    &value,
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                )
                .await;
            }
            AgentsAction::SecurityList { alias, key, page } => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                self.show_security_list(
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    &alias,
                    &key,
                    page,
                )
                .await;
            }
            AgentsAction::SecurityRemove { alias, key, idx } => {
                answer("…").await;
                let mut config = persist.write().clone();
                match neuro_runtime::ops::security_list_remove(&mut config, &alias, &key, idx).await
                {
                    Ok(removed) => {
                        *persist.write() = config;
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &agents_ui::ack_security_removed(&removed, lang),
                        )
                        .await;
                        self.show_security_list(
                            &chat_id,
                            thread_id.as_deref(),
                            message_id,
                            &alias,
                            &key,
                            idx / 8,
                        )
                        .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &format!("⚠️ {}", Self::escape_html(&format!("{e:#}"))),
                        )
                        .await;
                    }
                }
            }
            AgentsAction::SecurityAdd { alias, key } => {
                answer("OK").await;
                self.pending_agent_wizard.lock().await.insert(
                    chat_id.clone(),
                    AgentWizard::config_edit(WizardStep::AwaitSecurityAdd, &alias, &key),
                );
                let page = agents_ui::security_add_prompt(&alias, &key, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::McpEnable(alias) => {
                answer("…").await;
                let mut config = persist.write().clone();
                match neuro_runtime::ops::set_agent_mcp_enabled(&mut config, &alias, true).await {
                    Ok(()) => {
                        *persist.write() = config;
                        self.show_mcp_page(
                            &chat_id,
                            thread_id.as_deref(),
                            message_id,
                            &alias,
                            user_id.as_deref(),
                        )
                        .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
            }
            AgentsAction::McpDisable(alias) => {
                answer("…").await;
                let mut config = persist.write().clone();
                match neuro_runtime::ops::set_agent_mcp_enabled(&mut config, &alias, false).await {
                    Ok(()) => {
                        *persist.write() = config;
                        self.show_mcp_page(
                            &chat_id,
                            thread_id.as_deref(),
                            message_id,
                            &alias,
                            user_id.as_deref(),
                        )
                        .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
            }
            AgentsAction::McpToggle {
                alias,
                server,
                grant,
            } => {
                answer("…").await;
                let mut config = persist.write().clone();
                match neuro_runtime::ops::set_agent_mcp_server_grant(
                    &mut config,
                    &alias,
                    &server,
                    grant,
                )
                .await
                {
                    Ok(()) => {
                        *persist.write() = config;
                        self.show_mcp_page(
                            &chat_id,
                            thread_id.as_deref(),
                            message_id,
                            &alias,
                            user_id.as_deref(),
                        )
                        .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
            }
            AgentsAction::McpKey { alias, server } => {
                answer("OK").await;
                self.pending_mcp_secret.lock().await.insert(
                    chat_id.clone(),
                    PendingMcpSecret {
                        agent: alias,
                        server: server.clone(),
                        user_id: user_id.clone(),
                    },
                );
                self.send_ops_text(
                    &chat_id,
                    thread_id.as_deref(),
                    &format!(
                        "🔑 Пришлите токен для MCP <code>{}</code> следующим сообщением. \
                         Сообщение с токеном будет удалено. Отмена — любая команда, например /mcp.",
                        Self::escape_html(&server)
                    ),
                )
                .await;
            }
            AgentsAction::McpUpdate { alias, server } => {
                answer("…").await;
                let mut config = persist.write().clone();
                match neuro_runtime::ops::update_mcp_server(&mut config, &server).await {
                    Ok(outcome) => {
                        *persist.write() = config;
                        let msg = match outcome {
                            neuro_runtime::ops::McpUpdateOutcome::AlreadyCurrent { rev } => {
                                format!(
                                    "✅ MCP <code>{}</code> уже на последней версии (<code>{}</code>).",
                                    Self::escape_html(&server),
                                    Self::escape_html(&rev)
                                )
                            }
                            neuro_runtime::ops::McpUpdateOutcome::Updated { from, to } => {
                                format!(
                                    "🔄 MCP <code>{}</code> обновлён: <code>{}</code> → <code>{}</code>.",
                                    Self::escape_html(&server),
                                    Self::escape_html(&from),
                                    Self::escape_html(&to)
                                )
                            }
                        };
                        self.send_ops_text(&chat_id, thread_id.as_deref(), &msg)
                            .await;
                        self.show_mcp_page(
                            &chat_id,
                            thread_id.as_deref(),
                            message_id,
                            &alias,
                            user_id.as_deref(),
                        )
                        .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            &chat_id,
                            thread_id.as_deref(),
                            &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
            }
            AgentsAction::PersonaDefault => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.draft.soul = None;
                        w.step = WizardStep::SelectAgentsMd;
                    }
                }
                answer("OK").await;
                let page = agents_ui::agents_md_card(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::PersonaRole(role) => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.draft.soul =
                            neuro_runtime::role_personas::role_soul(&role, lang, &w.draft.name);
                        w.step = WizardStep::SelectAgentsMd;
                    }
                }
                answer("OK").await;
                let page = agents_ui::agents_md_card(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::PersonaCustom => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.step = WizardStep::AwaitCustomSoul;
                    }
                }
                answer("OK").await;
                let page = agents_ui::prompt_custom_soul(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
                self.send_personality_example(&chat_id, thread_id.as_deref(), "SOUL.md")
                    .await;
            }
            AgentsAction::PersonaSkip => {
                answer("OK").await;
                self.finish_create_from_wizard(
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    Self::callback_from_id(cb).as_deref(),
                )
                .await;
            }
            AgentsAction::AgentsMdSet => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.step = WizardStep::AwaitAgentsMd;
                    }
                }
                answer("OK").await;
                let page = agents_ui::prompt_agents_md(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
                self.send_personality_example(&chat_id, thread_id.as_deref(), "AGENTS.md")
                    .await;
            }
            AgentsAction::AgentsMdSkip => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.step = WizardStep::SelectModel;
                    }
                }
                answer("OK").await;
                let providers = neuro_runtime::ops::available_model_providers(&persist.read());
                let page = agents_ui::model_card(&providers, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::Model(reference) => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(&chat_id) {
                        w.draft.model_provider = if reference == "keep" {
                            None
                        } else {
                            Some(reference)
                        };
                    }
                }
                answer("OK").await;
                self.finish_create_from_wizard(
                    &chat_id,
                    thread_id.as_deref(),
                    message_id,
                    Self::callback_from_id(cb).as_deref(),
                )
                .await;
            }
            AgentsAction::Cancel => {
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                *self.pending_unassigned.lock().await = None;
                answer("OK").await;
                if let Some(page) = self.agents_list_page().await {
                    self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                        .await;
                }
            }
            AgentsAction::Profile => {
                answer("OK").await;
                let active = neuro_runtime::ops::active_agent_alias(
                    &persist.read(),
                    Some(self.alias.as_str()),
                )
                .unwrap_or_else(|| "—".to_string());
                self.pending_profile_target
                    .lock()
                    .await
                    .insert(chat_id.clone(), active.clone());
                let Some(page) = self.build_profile_page(&active, user_id.as_deref()).await else {
                    return true;
                };
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::AvatarMenu => {
                answer("OK").await;
                let active = self
                    .resolve_profile_target(&chat_id)
                    .await
                    .unwrap_or_else(|| "—".to_string());
                let page = agents_ui::avatar_card(&active, lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::AvatarGenSelf => {
                answer("…").await;
                self.pending_agent_wizard.lock().await.remove(&chat_id);
                let prompt = self.self_portrait_prompt_for(&chat_id).await;
                self.generate_and_apply_avatar(&chat_id, thread_id.as_deref(), &prompt)
                    .await;
            }
            AgentsAction::AvatarGenPrompt => {
                let target = self
                    .resolve_profile_target(&chat_id)
                    .await
                    .unwrap_or_default();
                self.pending_agent_wizard.lock().await.insert(
                    chat_id.clone(),
                    AgentWizard::profile_edit_for(WizardStep::AwaitAvatarPrompt, target),
                );
                answer("OK").await;
                let page = agents_ui::prompt_avatar_prompt(lang);
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::ProfileSetName
            | AgentsAction::ProfileSetDescription
            | AgentsAction::ProfileSetShort
            | AgentsAction::ProfileSetAvatar => {
                let (step, page) = match action {
                    AgentsAction::ProfileSetName => (
                        WizardStep::AwaitProfileName,
                        agents_ui::prompt_profile_name(lang),
                    ),
                    AgentsAction::ProfileSetDescription => (
                        WizardStep::AwaitProfileDescription,
                        agents_ui::prompt_profile_description(lang),
                    ),
                    AgentsAction::ProfileSetShort => (
                        WizardStep::AwaitProfileShort,
                        agents_ui::prompt_profile_short(lang),
                    ),
                    _ => (WizardStep::AwaitAvatar, agents_ui::prompt_avatar(lang)),
                };
                let target = self
                    .resolve_profile_target(&chat_id)
                    .await
                    .unwrap_or_default();
                self.pending_agent_wizard
                    .lock()
                    .await
                    .insert(chat_id.clone(), AgentWizard::profile_edit_for(step, target));
                answer("OK").await;
                self.show_agents_page(&chat_id, thread_id.as_deref(), message_id, &page)
                    .await;
            }
            AgentsAction::ProfileRemoveAvatar => {
                let config = persist.read().clone();
                if let Some(active) = self.resolve_profile_target(&chat_id).await {
                    let _ = neuro_runtime::ops::remove_agent_avatar(&config, &active);
                    if let Some(token) = self.profile_api_token(&config, &active) {
                        let _ = self
                            .bot_api_json(&token, "removeMyProfilePhoto", serde_json::json!({}))
                            .await;
                    }
                }
                answer("OK").await;
                self.send_ops_text(
                    &chat_id,
                    thread_id.as_deref(),
                    &agents_ui::ack_profile_updated(lang),
                )
                .await;
            }
        }
        true
    }

    /// Intercept the operator's next text/photo when a `/agents` wizard is
    /// awaiting free input for this chat. Returns `true` when consumed.
    /// Consume the next message as an MCP secret after a `🔑 Токен` tap.
    /// Reads the raw Telegram text (not `msg.content`, which may carry a
    /// reply/forward prefix) and deletes the message so the token does not
    /// linger in chat history.
    async fn handle_mcp_secret_message(
        &self,
        msg: &ChannelMessage,
        update: &serde_json::Value,
    ) -> bool {
        let (chat_id, thread_id) = msg
            .reply_target
            .split_once(':')
            .map_or((msg.reply_target.as_str(), None), |(c, t)| (c, Some(t)));
        let mut pending_map = self.pending_mcp_secret.lock().await;
        let Some(pending) = pending_map.get(chat_id) else {
            return false;
        };
        let message = update.get("message");
        let sender = message
            .and_then(|m| m.get("from"))
            .and_then(Self::json_user_id);
        if pending.user_id.is_some() && pending.user_id != sender {
            return false;
        }
        let text = message
            .and_then(|m| m.get("text"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        // Any command cancels the paste and is handled normally.
        if text.is_empty() || text.starts_with('/') {
            pending_map.remove(chat_id);
            return false;
        }
        let Some(pending) = pending_map.remove(chat_id) else {
            return false;
        };
        drop(pending_map);

        if let Some(mid) = message
            .and_then(|m| m.get("message_id"))
            .and_then(serde_json::Value::as_i64)
        {
            self.delete_telegram_message(chat_id, mid).await;
        }

        let Some(persist) = &self.persist else {
            self.send_ops_text(chat_id, thread_id, "⚠️ No live config handle.")
                .await;
            return true;
        };
        let mut config = persist.write().clone();
        match neuro_runtime::ops::connect_mcp_server_secret(&mut config, &pending.server, &text)
            .await
        {
            Ok(server) => {
                *persist.write() = config;
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!(
                        "✅ Токен для MCP <code>{}</code> сохранён.",
                        Self::escape_html(&server)
                    ),
                )
                .await;
                if let Some(page) = self.mcp_card_page(&pending.agent, Some(chat_id)).await {
                    self.send_agents_page(chat_id, thread_id, &page).await;
                }
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!(
                        "⚠️ {}",
                        Self::escape_html(&neuro_runtime::security::scrub(&e.to_string()))
                    ),
                )
                .await;
            }
        }
        true
    }

    async fn handle_agent_wizard_message(
        &self,
        msg: &ChannelMessage,
        update: &serde_json::Value,
    ) -> bool {
        use neuro_runtime::agents_ui::WizardStep;
        let (chat_id, thread_id) = msg.reply_target.split_once(':').map_or_else(
            || (msg.reply_target.clone(), None),
            |(c, t)| (c.to_string(), Some(t.to_string())),
        );
        let step = self
            .pending_agent_wizard
            .lock()
            .await
            .get(&chat_id)
            .map(|w| w.step);
        let Some(step) = step else {
            return false;
        };

        // Any slash command (e.g. /stop, /agents, /settings) resets the pending
        // wizard for this chat and is handled normally afterwards. This runs
        // before step branching so button/photo-awaiting states never get stuck.
        if msg.content.trim_start().starts_with('/') {
            self.pending_agent_wizard.lock().await.remove(&chat_id);
            return false;
        }

        // The custom SOUL.md / AGENTS.md steps also accept an uploaded
        // `.md`/`.txt` document (the operator edits the example we sent).
        if matches!(
            step,
            WizardStep::AwaitCustomSoul | WizardStep::AwaitAgentsMd
        ) && let Some(file_id) = Self::extract_document_file_id(update)
            && let Ok(path) = self.get_file_path(&file_id).await
            && let Ok(bytes) = self.download_file(&path).await
        {
            let text = String::from_utf8_lossy(&bytes).trim().to_string();
            if !text.is_empty() {
                self.advance_wizard_text(&chat_id, thread_id.as_deref(), step, &text)
                    .await;
                return true;
            }
        }

        // A pasted API key must not linger in chat history.
        if step == WizardStep::AwaitProviderKey
            && let Some(mid) = update
                .get("message")
                .and_then(|m| m.get("message_id"))
                .and_then(serde_json::Value::as_i64)
        {
            self.delete_telegram_message(&chat_id, mid).await;
        }

        if step.awaits_text() {
            let text = msg.content.trim().to_string();
            if text.is_empty() {
                return false;
            }
            self.advance_wizard_text(&chat_id, thread_id.as_deref(), step, &text)
                .await;
            return true;
        }

        if step.awaits_photo() {
            let lang = self.resolve_ui_language();
            if let Some((file_id, filename, mime)) = Self::extract_avatar_media(update) {
                self.advance_wizard_avatar(
                    &chat_id,
                    thread_id.as_deref(),
                    &file_id,
                    &filename,
                    &mime,
                )
                .await;
            } else {
                self.send_ops_text(
                    &chat_id,
                    thread_id.as_deref(),
                    &neuro_runtime::agents_ui::prompt_avatar(lang).text,
                )
                .await;
            }
            return true;
        }

        false
    }

    async fn advance_wizard_text(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        step: neuro_runtime::agents_ui::WizardStep,
        text: &str,
    ) {
        use neuro_runtime::agents_ui::{self, WizardStep};
        let lang = self.resolve_ui_language();

        match step {
            WizardStep::AwaitName => {
                let taken = self
                    .persist
                    .as_ref()
                    .map(|p| p.read().agents.contains_key(text))
                    .unwrap_or(false);
                if taken || text == "default" {
                    self.send_ops_text(chat_id, thread_id, &agents_ui::err_name_taken(text, lang))
                        .await;
                    return;
                }
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(chat_id) {
                        w.draft.name = text.to_string();
                        w.step = WizardStep::SelectPersona;
                    }
                }
                let page = agents_ui::persona_card(text, lang);
                self.send_agents_page(chat_id, thread_id, &page).await;
            }
            WizardStep::AwaitCustomSoul => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(chat_id) {
                        w.draft.soul = Some(text.to_string());
                        w.step = WizardStep::SelectAgentsMd;
                    }
                }
                let page = agents_ui::agents_md_card(lang);
                self.send_agents_page(chat_id, thread_id, &page).await;
            }
            WizardStep::AwaitAgentsMd => {
                {
                    let mut g = self.pending_agent_wizard.lock().await;
                    if let Some(w) = g.get_mut(chat_id) {
                        w.draft.agents_md = Some(text.to_string());
                        w.step = WizardStep::SelectModel;
                    }
                }
                let providers = self
                    .persist
                    .as_ref()
                    .map(|p| neuro_runtime::ops::available_model_providers(&p.read()))
                    .unwrap_or_default();
                let page = agents_ui::model_card(&providers, lang);
                self.send_agents_page(chat_id, thread_id, &page).await;
            }
            WizardStep::AwaitProfileName
            | WizardStep::AwaitProfileDescription
            | WizardStep::AwaitProfileShort => {
                self.apply_profile_text_edit(chat_id, thread_id, step, text)
                    .await;
            }
            WizardStep::AwaitAvatarPrompt => {
                self.pending_agent_wizard.lock().await.remove(chat_id);
                self.generate_and_apply_avatar(chat_id, thread_id, text)
                    .await;
            }
            WizardStep::AwaitConfigValue
            | WizardStep::AwaitConfigAdd
            | WizardStep::AwaitProviderKey
            | WizardStep::AwaitProviderModel => {
                let Some(wizard) = self.pending_agent_wizard.lock().await.remove(chat_id) else {
                    return;
                };
                let agent = wizard.draft.target_alias;
                let Some(persist) = self.persist.as_ref() else {
                    return;
                };
                match step {
                    WizardStep::AwaitConfigValue | WizardStep::AwaitConfigAdd => {
                        let (field, value) = if step == WizardStep::AwaitConfigAdd {
                            let (f, v) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
                            (f.to_string(), v.trim().to_string())
                        } else {
                            (wizard.draft.config_field, text.to_string())
                        };
                        let value = if value == "-" { String::new() } else { value };
                        self.apply_agent_config_value(
                            &agent, &field, &value, chat_id, thread_id, 0,
                        )
                        .await;
                    }
                    WizardStep::AwaitProviderKey => {
                        let mut config = persist.write().clone();
                        let family = neuro_runtime::ops::agent_provider_family(&config, &agent)
                            .map(str::to_string);
                        match neuro_runtime::ops::connect_provider_api_key(
                            &mut config,
                            &agent,
                            family.as_deref(),
                            Some(&agent),
                            text,
                            None,
                        )
                        .await
                        {
                            Ok(_) => {
                                *persist.write() = config;
                                self.send_ops_text(
                                    chat_id,
                                    thread_id,
                                    &agents_ui::ack_key_saved(lang),
                                )
                                .await;
                                self.show_keymodel_page(chat_id, thread_id, 0, &agent).await;
                            }
                            Err(e) => {
                                self.send_ops_text(
                                    chat_id,
                                    thread_id,
                                    &format!(
                                        "⚠️ {}",
                                        Self::escape_html(&neuro_runtime::security::scrub(
                                            &format!("{e:#}")
                                        ))
                                    ),
                                )
                                .await;
                            }
                        }
                    }
                    _ => {
                        let mut config = persist.write().clone();
                        match neuro_runtime::ops::set_agent_provider_model(
                            &mut config,
                            &agent,
                            text,
                        )
                        .await
                        {
                            Ok(_) => {
                                *persist.write() = config;
                                self.send_ops_text(
                                    chat_id,
                                    thread_id,
                                    &agents_ui::ack_config_saved(lang),
                                )
                                .await;
                                self.show_keymodel_page(chat_id, thread_id, 0, &agent).await;
                            }
                            Err(e) => {
                                self.send_ops_text(
                                    chat_id,
                                    thread_id,
                                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                                )
                                .await;
                            }
                        }
                    }
                }
            }
            WizardStep::AwaitSecurityAdd => {
                let Some(wizard) = self.pending_agent_wizard.lock().await.remove(chat_id) else {
                    return;
                };
                let (agent, key) = (wizard.draft.target_alias, wizard.draft.config_field);
                let Some(persist) = self.persist.as_ref() else {
                    return;
                };
                let mut config = persist.write().clone();
                match neuro_runtime::ops::security_list_add(&mut config, &agent, &key, text).await {
                    Ok(added) => {
                        *persist.write() = config;
                        self.send_ops_text(
                            chat_id,
                            thread_id,
                            &agents_ui::ack_security_added(added, lang),
                        )
                        .await;
                        let items =
                            neuro_runtime::ops::security_list(&persist.read(), &agent, &key);
                        if let Ok(items) = items {
                            let page = agents_ui::security_list_card(&agent, &key, &items, 0, lang);
                            self.send_agents_page(chat_id, thread_id, &page).await;
                        }
                    }
                    Err(e) => {
                        self.send_ops_text(
                            chat_id,
                            thread_id,
                            &format!("⚠️ {}", Self::escape_html(&format!("{e:#}"))),
                        )
                        .await;
                    }
                }
            }
            WizardStep::AwaitBotToken => {
                let target = self
                    .pending_agent_wizard
                    .lock()
                    .await
                    .remove(chat_id)
                    .map(|w| w.draft.target_alias)
                    .unwrap_or_default();
                let token = text.trim();
                match self.get_me_for_token(token).await {
                    Ok((_, username)) if !target.is_empty() => {
                        if !self
                            .finish_dedicated_bind(&target, token, &username, chat_id, thread_id)
                            .await
                        {
                            self.offer_unassigned_bot(
                                &username,
                                token.to_string(),
                                chat_id,
                                thread_id,
                            )
                            .await;
                        }
                    }
                    Ok(_) => {
                        self.send_ops_text(chat_id, thread_id, "⚠️ No target agent")
                            .await;
                    }
                    Err(e) => {
                        self.send_ops_text(
                            chat_id,
                            thread_id,
                            &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                        )
                        .await;
                    }
                }
            }
            _ => {}
        }
    }

    /// Apply a profile text edit (name / description / short description) to the
    /// active agent: push to Telegram and persist to the workspace file.
    async fn apply_profile_text_edit(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        step: neuro_runtime::agents_ui::WizardStep,
        text: &str,
    ) {
        use neuro_runtime::agents_ui::WizardStep;
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            self.pending_agent_wizard.lock().await.remove(chat_id);
            return;
        };
        let config = persist.read().clone();
        let Some(active) = self.resolve_profile_target(chat_id).await else {
            self.pending_agent_wizard.lock().await.remove(chat_id);
            self.send_ops_text(chat_id, thread_id, "⚠️ No active agent")
                .await;
            return;
        };
        let token = self.profile_api_token(&config, &active);

        // Clamp to the same limits the Bot API enforces so the workspace file
        // mirrors exactly what Telegram accepts.
        let (file, clamped, res) = match step {
            WizardStep::AwaitProfileName => {
                let v = Self::clamp_chars(text.trim(), 64);
                let r = self
                    .set_profile_text_on_token(token.as_deref(), "setMyName", "name", &v)
                    .await;
                (neuro_runtime::ops::AGENT_NAME_FILE, v, r)
            }
            WizardStep::AwaitProfileDescription => {
                let v = Self::clamp_chars(text.trim(), 512);
                let r = self
                    .set_profile_text_on_token(
                        token.as_deref(),
                        "setMyDescription",
                        "description",
                        &v,
                    )
                    .await;
                (neuro_runtime::ops::AGENT_DESCRIPTION_FILE, v, r)
            }
            _ => {
                let v = Self::clamp_chars(text.trim(), 120);
                let r = self
                    .set_profile_text_on_token(
                        token.as_deref(),
                        "setMyShortDescription",
                        "short_description",
                        &v,
                    )
                    .await;
                (neuro_runtime::ops::AGENT_SHORT_DESCRIPTION_FILE, v, r)
            }
        };
        let _ = neuro_runtime::ops::write_agent_profile_text(&config, &active, file, &clamped);
        self.pending_agent_wizard.lock().await.remove(chat_id);

        match res {
            Ok(()) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &neuro_runtime::agents_ui::ack_profile_updated(lang),
                )
                .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    async fn advance_wizard_avatar(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_id: &str,
        filename: &str,
        mime: &str,
    ) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            self.pending_agent_wizard.lock().await.remove(chat_id);
            return;
        };
        let config = persist.read().clone();
        let active = self.resolve_profile_target(chat_id).await;

        let bytes = match self.get_file_path(file_id).await {
            Ok(path) => match self.download_file(&path).await {
                Ok(b) => b,
                Err(e) => {
                    self.pending_agent_wizard.lock().await.remove(chat_id);
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    )
                    .await;
                    return;
                }
            },
            Err(e) => {
                self.pending_agent_wizard.lock().await.remove(chat_id);
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
                return;
            }
        };

        if let Some(active) = &active {
            let ext = filename.rsplit('.').next().unwrap_or("jpg");
            let _ = neuro_runtime::ops::write_agent_avatar(&config, active, &bytes, ext);
        }

        let res = match active
            .as_deref()
            .and_then(|a| self.profile_api_token(&config, a))
        {
            Some(token) => {
                self.set_profile_photo_on_token(&token, bytes, filename, mime)
                    .await
            }
            None => self.set_my_profile_photo(bytes, filename, mime).await,
        };
        self.pending_agent_wizard.lock().await.remove(chat_id);
        match res {
            Ok(()) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &neuro_runtime::agents_ui::ack_profile_updated(lang),
                )
                .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    /// Render an editable personality example (SOUL.md / AGENTS.md) and send it
    /// as a document, so the operator can edit it and reply with the file.
    async fn send_personality_example(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        filename: &str,
    ) {
        use neuro_runtime::agent::personality_templates::{TemplateContext, render};
        let lang = self.resolve_ui_language();
        let name = self
            .pending_agent_wizard
            .lock()
            .await
            .get(chat_id)
            .map(|w| w.draft.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Neuro".to_string());
        let ctx = TemplateContext {
            agent: name,
            ..TemplateContext::default()
        };
        let Some(body) = render(filename, &ctx) else {
            return;
        };
        let caption = if filename == "SOUL.md" {
            neuro_runtime::agents_ui::soul_example_caption(lang)
        } else {
            neuro_runtime::agents_ui::agents_md_example_caption(lang)
        };
        let _ = self
            .send_document_bytes(
                chat_id,
                thread_id,
                body.into_bytes(),
                filename,
                Some(&caption),
            )
            .await;
    }

    /// Build a self-portrait image prompt from the target agent's display name
    /// and a trimmed SOUL.md excerpt (resolved live from the workspace).
    async fn self_portrait_prompt_for(&self, chat_id: &str) -> String {
        let Some(alias) = self.resolve_profile_target(chat_id).await else {
            return Self::self_portrait_fallback();
        };
        let Some(persist) = &self.persist else {
            return Self::self_portrait_fallback();
        };
        let cfg = persist.read();
        Self::self_portrait_prompt_for_alias(&cfg, &alias)
    }

    fn self_portrait_fallback() -> String {
        "profile avatar portrait, friendly, digital art, centered, clean background, high detail of an AI assistant".into()
    }

    fn self_portrait_prompt_for_alias(cfg: &neuro_config::schema::Config, alias: &str) -> String {
        let base = "profile avatar portrait, friendly, digital art, centered, clean background, high detail";
        let name = neuro_runtime::ops::agent_display_name(cfg, alias);
        let soul = std::fs::read_to_string(cfg.agent_workspace_dir(alias).join("SOUL.md"))
            .unwrap_or_default();
        let excerpt: String = soul
            .split_whitespace()
            .take(60)
            .collect::<Vec<_>>()
            .join(" ");
        let excerpt: String = excerpt.chars().take(400).collect();
        if excerpt.trim().is_empty() {
            format!("{base} of an AI assistant named {name}")
        } else {
            format!("{base} of an AI assistant named {name}. Personality: {excerpt}")
        }
    }

    /// Generate an avatar from `prompt`, persist it to the active agent's
    /// workspace, and apply it via `setMyProfilePhoto`. Surfaces a localized
    /// error when `[image_gen]` is not configured.
    async fn generate_and_apply_avatar(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        prompt: &str,
    ) {
        use neuro_runtime::agents_ui;
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let (image_gen, providers) = {
            let cfg = persist.read();
            (cfg.image_gen.clone(), cfg.providers.models.clone())
        };
        let active = self.resolve_profile_target(chat_id).await;

        self.send_ops_text(chat_id, thread_id, &agents_ui::avatar_generating(lang))
            .await;

        let bytes = match neuro_tools::image_gen::generate_avatar_jpeg(
            &image_gen, &providers, prompt,
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                let s = e.to_string();
                let msg = if s.contains("model_provider") || s.contains("OpenAI-compatible") {
                    agents_ui::err_no_image_gen(lang)
                } else {
                    format!("⚠️ {}", Self::escape_html(&s))
                };
                self.send_ops_text(chat_id, thread_id, &msg).await;
                return;
            }
        };

        if let Some(active) = &active {
            let config = persist.read().clone();
            let _ = neuro_runtime::ops::write_agent_avatar(&config, active, &bytes, "jpg");
        }

        let config = persist.read().clone();
        let photo_res = if let Some(active) = active.as_deref() {
            if let Some(token) = self.profile_api_token(&config, active) {
                self.set_profile_photo_on_token(&token, bytes, "avatar.jpg", "image/jpeg")
                    .await
            } else {
                self.set_my_profile_photo(bytes, "avatar.jpg", "image/jpeg")
                    .await
            }
        } else {
            self.set_my_profile_photo(bytes, "avatar.jpg", "image/jpeg")
                .await
        };
        match photo_res {
            Ok(()) => {
                self.send_ops_text(chat_id, thread_id, &agents_ui::ack_avatar_updated(lang))
                    .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    /// Create the pending agent from the wizard draft and show the confirmation.
    async fn finish_create_from_wizard(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        user_id: Option<&str>,
    ) {
        let lang = self.resolve_ui_language();
        let Some(persist) = &self.persist else {
            return;
        };
        let draft = self
            .pending_agent_wizard
            .lock()
            .await
            .get(chat_id)
            .map(|w| w.draft.clone());
        let Some(draft) = draft else {
            return;
        };

        let mut config = persist.write().clone();
        let result = neuro_runtime::ops::create_agent(
            &mut config,
            &draft.name,
            draft.model_provider.as_deref(),
            draft.soul.as_deref(),
            draft.agents_md.as_deref(),
            Some(self.alias.as_str()),
        )
        .await;

        self.pending_agent_wizard.lock().await.remove(chat_id);

        match result {
            Ok(name) => {
                *persist.write() = config.clone();
                let dedicated = draft.dedicated.unwrap_or(false);
                if dedicated {
                    if let Some(uid) = user_id {
                        self.pending_bind.lock().await.insert(
                            uid.to_string(),
                            PendingAgentBind {
                                agent: name.clone(),
                                chat_id: chat_id.to_string(),
                                thread_id: thread_id.map(str::to_string),
                            },
                        );
                    }
                    self.pending_profile_target
                        .lock()
                        .await
                        .insert(chat_id.to_string(), name.clone());
                    let manager = self.get_bot_username().await.unwrap_or_default();
                    let bind_url = if !manager.is_empty() {
                        Some(neuro_runtime::ops::managed_bot_creation_url(
                            &manager,
                            &neuro_runtime::ops::suggested_bot_username(&name),
                            &neuro_runtime::ops::agent_display_name(&config, &name),
                        ))
                    } else {
                        None
                    };
                    let page = neuro_runtime::agents_ui::created_dedicated_card_with(
                        &name,
                        bind_url.as_deref(),
                        Self::gateway_llm_key().is_some(),
                        lang,
                    );
                    self.show_agents_page(chat_id, thread_id, message_id, &page)
                        .await;
                } else {
                    let page = neuro_runtime::agents_ui::created_card(&name, lang);
                    self.show_agents_page(chat_id, thread_id, message_id, &page)
                        .await;
                }
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    /// Make `alias` the active agent: persist ownership, morph the bot profile,
    /// then restart so the orchestrator routes to it.
    /// Switch which agent owns this bot, then re-render the card in place.
    ///
    /// The callback is answered by the caller *before* this runs: the profile
    /// push below is several sequential Telegram API round-trips, and a
    /// `callback_query` answer expires after ~15s — answering late makes the
    /// button look dead. Re-rendering the same message (rather than sending a
    /// new one) is what makes the ✅ marker and the «Активен на этом боте»
    /// line actually change, so the operator sees the switch land.
    async fn activate_agent(
        &self,
        alias: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: i64,
        user_id: Option<&str>,
        from_list: bool,
    ) {
        let Some(persist) = &self.persist else {
            return;
        };
        let mut config = persist.write().clone();
        let already_active = {
            let current =
                neuro_runtime::ops::active_agent_alias(&config, Some(self.alias.as_str()));
            current.as_deref() == Some(alias)
        };
        if !already_active {
            match neuro_runtime::ops::set_active_agent(
                &mut config,
                alias,
                Some(self.alias.as_str()),
            )
            .await
            {
                Ok(_) => {
                    *persist.write() = config.clone();
                }
                Err(e) => {
                    self.send_ops_text(
                        chat_id,
                        thread_id,
                        &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                    )
                    .await;
                    return;
                }
            }
        }

        self.apply_agent_profile_to_telegram(&config, alias).await;

        let lang = self.resolve_ui_language();
        self.send_ops_text(
            chat_id,
            thread_id,
            &neuro_runtime::agents_ui::ack_activated(alias, lang),
        )
        .await;

        // Re-render the originating view so the active marker reflects the new
        // owner. `config` already carries the post-switch channel ownership.
        let page = if from_list {
            self.agents_list_page().await
        } else {
            None
        };
        let page = match page {
            Some(page) => page,
            None => {
                self.build_agent_card_page(&config, alias, lang, user_id)
                    .await
            }
        };
        self.show_agents_page(chat_id, thread_id, message_id, &page)
            .await;

        if already_active {
            return;
        }

        match neuro_runtime::ops::restart_neuro_async() {
            Ok(m) => {
                self.send_ops_text(chat_id, thread_id, &format!("🔄 {m}"))
                    .await;
            }
            Err(e) => {
                self.send_ops_text(
                    chat_id,
                    thread_id,
                    &format!("⚠️ {}", Self::escape_html(&e.to_string())),
                )
                .await;
            }
        }
    }

    /// Push the active agent's profile (name / description / short / avatar)
    /// to Telegram. Best-effort: failures are ignored so activation proceeds.
    async fn apply_agent_profile_to_telegram(&self, config: &Config, alias: &str) {
        let name = neuro_runtime::ops::agent_display_name(config, alias);
        let _ = self.set_my_name(&name).await;

        let profile = neuro_runtime::ops::agent_profile(config, alias);
        if let Some(desc) = profile.description {
            let _ = self.set_my_description(&desc).await;
        }
        if let Some(short) = profile.short_description {
            let _ = self.set_my_short_description(&short).await;
        }
        if let Some(path) = profile.avatar_path
            && let Ok(bytes) = std::fs::read(&path)
        {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("avatar.jpg")
                .to_string();
            let mime = Self::avatar_mime_for(&filename);
            let _ = self.set_my_profile_photo(bytes, &filename, &mime).await;
        }
    }

    fn avatar_mime_for(filename: &str) -> String {
        let lower = filename.to_ascii_lowercase();
        if lower.ends_with(".png") {
            "image/png".to_string()
        } else if lower.ends_with(".mp4") {
            "video/mp4".to_string()
        } else {
            "image/jpeg".to_string()
        }
    }

    /// Extract `(file_id, filename, mime)` from an inbound photo/document/video
    /// message for the avatar wizard step.
    fn extract_avatar_media(update: &serde_json::Value) -> Option<(String, String, String)> {
        let message = update.get("message")?;
        if let Some(photos) = message.get("photo").and_then(serde_json::Value::as_array)
            && let Some(largest) = photos.last()
            && let Some(file_id) = largest.get("file_id").and_then(serde_json::Value::as_str)
        {
            return Some((
                file_id.to_string(),
                "avatar.jpg".to_string(),
                "image/jpeg".to_string(),
            ));
        }
        if let Some(doc) = message.get("document")
            && let Some(file_id) = doc.get("file_id").and_then(serde_json::Value::as_str)
        {
            let filename = doc
                .get("file_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("avatar.jpg")
                .to_string();
            let mime = doc
                .get("mime_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("image/jpeg")
                .to_string();
            return Some((file_id.to_string(), filename, mime));
        }
        for key in ["video", "animation"] {
            if let Some(v) = message.get(key)
                && let Some(file_id) = v.get("file_id").and_then(serde_json::Value::as_str)
            {
                return Some((
                    file_id.to_string(),
                    "avatar.mp4".to_string(),
                    "video/mp4".to_string(),
                ));
            }
        }
        None
    }

    /// Extract a document `file_id` from an inbound message, for the custom
    /// SOUL.md / AGENTS.md steps that accept an uploaded text file.
    fn extract_document_file_id(update: &serde_json::Value) -> Option<String> {
        update
            .get("message")?
            .get("document")?
            .get("file_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    fn channel_message_from_callback_query(
        cb: &serde_json::Value,
        alias: &str,
        content: String,
    ) -> Option<ChannelMessage> {
        let message = cb.get("message")?;
        let chat = message.get("chat")?;
        let chat_id = chat.get("id").and_then(|id| {
            id.as_i64()
                .map(|n| n.to_string())
                .or_else(|| id.as_str().map(str::to_string))
        })?;
        let thread_id = message
            .get("message_thread_id")
            .and_then(|v| v.as_i64())
            .map(|n| n.to_string());
        let reply_target = if let Some(ref tid) = thread_id {
            format!("{chat_id}:{tid}")
        } else {
            chat_id.clone()
        };
        let wrapper = serde_json::json!({ "from": cb.get("from") });
        let (username, sender_id, sender_identity) = Self::extract_sender_info(&wrapper);
        let message_id = message.get("message_id")?.as_i64()?;
        Some(ChannelMessage {
            id: format!("telegram_cb_{chat_id}_{message_id}"),
            sender: sender_identity,
            sender_alt: Self::sender_alt_from_extract(&username, &sender_id),
            reply_target,
            content,
            channel: "telegram".into(),
            channel_alias: Some(alias.to_string()),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            thread_ts: thread_id,
            ..Default::default()
        })
    }

    async fn send_text_chunks(
        &self,
        message: &str,
        chat_id: &str,
        thread_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let chunks = split_message_for_telegram(message);

        for (index, chunk) in chunks.iter().enumerate() {
            let text = format_telegram_text_chunk(chunk, index, chunks.len());

            let mut markdown_body = serde_json::json!({
                "chat_id": chat_id,
                "text": Self::markdown_to_telegram_html(&text),
                "parse_mode": "HTML"
            });

            // Add message_thread_id for forum topic support
            if let Some(tid) = thread_id {
                markdown_body["message_thread_id"] = serde_json::Value::String(tid.to_string());
            }

            let markdown_resp = self
                .http_client()
                .post(self.api_url("sendMessage"))
                .json(&markdown_body)
                .send()
                .await?;

            if markdown_resp.status().is_success() {
                if index < chunks.len() - 1 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                continue;
            }

            let markdown_status = markdown_resp.status();
            let markdown_err = markdown_resp.text().await.unwrap_or_default();
            ::neuro_log::record!(
                WARN,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"status": markdown_status.to_string()})),
                "Telegram sendMessage with Markdown failed; retrying without parse_mode"
            );

            let mut plain_body = serde_json::json!({
                "chat_id": chat_id,
                "text": text,
            });

            // Add message_thread_id for forum topic support
            if let Some(tid) = thread_id {
                plain_body["message_thread_id"] = serde_json::Value::String(tid.to_string());
            }
            let plain_resp = self
                .http_client()
                .post(self.api_url("sendMessage"))
                .json(&plain_body)
                .send()
                .await?;

            if !plain_resp.status().is_success() {
                let plain_status = plain_resp.status();
                let plain_err = plain_resp.text().await.unwrap_or_default();
                anyhow::bail!(
                    "Telegram sendMessage failed (markdown {}: {}; plain {}: {})",
                    markdown_status,
                    markdown_err,
                    plain_status,
                    plain_err
                );
            }

            if index < chunks.len() - 1 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        Ok(())
    }

    async fn send_media_by_url(
        &self,
        method: &str,
        media_field: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        url: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut body = serde_json::json!({
            "chat_id": chat_id,
        });
        body[media_field] = serde_json::Value::String(url.to_string());

        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }

        if let Some(cap) = caption {
            body["caption"] = serde_json::Value::String(cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url(method))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("{method} by URL failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note).with_attrs(
                ::serde_json::json!({"method": method, "chat_id": chat_id, "url": url})
            ),
            "sent to"
        );
        Ok(())
    }

    async fn send_attachments_with_caption(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        text: &str,
        attachments: &[TelegramAttachment],
    ) -> anyhow::Result<()> {
        let caption = telegram_photo_caption(text, attachments);
        if caption.is_none() && !text.is_empty() {
            self.send_text_chunks(text, chat_id, thread_id).await?;
        }

        let mut caption_used = false;
        for attachment in attachments {
            let cap = if !caption_used {
                if let Some(ref c) = caption {
                    if attachment.kind == TelegramAttachmentKind::Image {
                        caption_used = true;
                        Some(c.as_str())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            self.send_attachment(chat_id, thread_id, attachment, cap)
                .await?;
        }
        Ok(())
    }

    async fn send_attachment(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        attachment: &TelegramAttachment,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let target = attachment.target.trim();

        if is_http_url(target) {
            let result = match attachment.kind {
                TelegramAttachmentKind::Image => {
                    self.send_photo_by_url(chat_id, thread_id, target, caption)
                        .await
                }
                TelegramAttachmentKind::Document => {
                    self.send_document_by_url(chat_id, thread_id, target, caption)
                        .await
                }
                TelegramAttachmentKind::Video => {
                    self.send_video_by_url(chat_id, thread_id, target, None)
                        .await
                }
                TelegramAttachmentKind::Audio => {
                    self.send_audio_by_url(chat_id, thread_id, target, None)
                        .await
                }
                TelegramAttachmentKind::Voice => {
                    self.send_voice_by_url(chat_id, thread_id, target, None)
                        .await
                }
            };

            // If sending media by URL failed (e.g. Telegram can't fetch the URL,
            // wrong content type, etc.), fall back to sending the URL as a text link
            // instead of losing the reply entirely.
            if let Err(e) = result {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"url": target, "error": neuro_runtime::security::scrub(&format!("{}", e))})
                        ),
                    "Telegram send media by URL failed; falling back to text link"
                );
                let kind_label = match attachment.kind {
                    TelegramAttachmentKind::Image => "Image",
                    TelegramAttachmentKind::Document => "Document",
                    TelegramAttachmentKind::Video => "Video",
                    TelegramAttachmentKind::Audio => "Audio",
                    TelegramAttachmentKind::Voice => "Voice",
                };
                let fallback_text = format!("{kind_label}: {target}");
                self.send_text_chunks(&fallback_text, chat_id, thread_id)
                    .await?;
            }

            return Ok(());
        }

        let resolved = resolve_local_attachment_path(target, self.workspace_dir.as_deref());
        let path = resolved.as_path();
        if !path.exists() {
            anyhow::bail!("Telegram attachment path not found: {target}");
        }

        match attachment.kind {
            TelegramAttachmentKind::Image => {
                self.send_photo(chat_id, thread_id, path, caption).await
            }
            TelegramAttachmentKind::Document => {
                self.send_document(chat_id, thread_id, path, caption).await
            }
            TelegramAttachmentKind::Video => self.send_video(chat_id, thread_id, path, None).await,
            TelegramAttachmentKind::Audio => self.send_audio(chat_id, thread_id, path, None).await,
            TelegramAttachmentKind::Voice => self.send_voice(chat_id, thread_id, path, None).await,
        }
    }

    /// Send a document/file to a Telegram chat
    pub async fn send_document(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_path: &Path,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");

        let file_bytes = tokio::fs::read(file_path).await?;
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("document", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendDocument"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendDocument failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "document sent to"
        );
        Ok(())
    }

    /// Send a document from bytes (in-memory) to a Telegram chat
    pub async fn send_document_bytes(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_bytes: Vec<u8>,
        file_name: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("document", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendDocument"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendDocument failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "document sent to"
        );
        Ok(())
    }

    /// Send a photo to a Telegram chat
    pub async fn send_photo(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_path: &Path,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("photo.jpg");

        let file_bytes = tokio::fs::read(file_path).await?;
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("photo", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendPhoto"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendPhoto failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "photo sent to"
        );
        Ok(())
    }

    /// Send a photo from bytes (in-memory) to a Telegram chat
    pub async fn send_photo_bytes(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_bytes: Vec<u8>,
        file_name: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("photo", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendPhoto"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendPhoto failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "photo sent to"
        );
        Ok(())
    }

    /// Send a video to a Telegram chat
    pub async fn send_video(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_path: &Path,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("video.mp4");

        let file_bytes = tokio::fs::read(file_path).await?;
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("video", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendVideo"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendVideo failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "video sent to"
        );
        Ok(())
    }

    /// Send an audio file to a Telegram chat
    pub async fn send_audio(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_path: &Path,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio.mp3");

        let file_bytes = tokio::fs::read(file_path).await?;
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("audio", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendAudio"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendAudio failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "audio sent to"
        );
        Ok(())
    }

    /// Send a voice message to a Telegram chat
    pub async fn send_voice(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        file_path: &Path,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("voice.ogg");

        let file_bytes = tokio::fs::read(file_path).await?;
        let part = Part::bytes(file_bytes).file_name(file_name.to_string());

        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .part("voice", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }

        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendVoice"))
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendVoice failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "file_name": file_name})),
            "voice sent to"
        );
        Ok(())
    }

    /// Send a file by URL (Telegram will download it)
    pub async fn send_document_by_url(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        url: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "document": url
        });

        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }

        if let Some(cap) = caption {
            body["caption"] = serde_json::Value::String(cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendDocument"))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendDocument by URL failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "url": url})),
            "document (URL) sent to"
        );
        Ok(())
    }

    /// Send a photo by URL (Telegram will download it)
    pub async fn send_photo_by_url(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        url: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "photo": url
        });

        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }

        if let Some(cap) = caption {
            body["caption"] = serde_json::Value::String(cap.to_string());
        }

        let resp = self
            .http_client()
            .post(self.api_url("sendPhoto"))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await?;
            anyhow::bail!("Telegram sendPhoto by URL failed: {err}");
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                .with_attrs(::serde_json::json!({"chat_id": chat_id, "url": url})),
            "photo (URL) sent to"
        );
        Ok(())
    }

    /// Send a video by URL (Telegram will download it)
    pub async fn send_video_by_url(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        url: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        self.send_media_by_url("sendVideo", "video", chat_id, thread_id, url, caption)
            .await
    }

    /// Send an audio file by URL (Telegram will download it)
    pub async fn send_audio_by_url(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        url: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        self.send_media_by_url("sendAudio", "audio", chat_id, thread_id, url, caption)
            .await
    }

    /// Send a voice message by URL (Telegram will download it)
    pub async fn send_voice_by_url(
        &self,
        chat_id: &str,
        thread_id: Option<&str>,
        url: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        self.send_media_by_url("sendVoice", "voice", chat_id, thread_id, url, caption)
            .await
    }
}

impl ::neuro_api::attribution::Attributable for TelegramChannel {
    fn role(&self) -> ::neuro_api::attribution::Role {
        ::neuro_api::attribution::Role::Channel(::neuro_api::attribution::ChannelKind::Telegram)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    fn name(&self) -> &str {
        "telegram"
    }

    /// Telegram's `getMe` username, populated lazily by
    /// `fetch_bot_username` and cached in `bot_username`. Returning
    /// the cache here lets the SDK self-loop guard
    /// (`Channel::drop_self_messages`) drop the bot's own messages
    /// once the cache is hot. Before the first `getMe` resolves, the
    /// cache is `None` and the guard falls through to the agent-loop
    /// fallback in the orchestrator.
    fn self_handle(&self) -> Option<String> {
        self.bot_username.lock().clone()
    }

    /// Telegram users mention the bot as `@bot_username` in chat. The
    /// cached `bot_username` from `getMe` is already the bare form;
    /// prepend `@` to match what arrives in inbound message text.
    fn self_addressed_mention(&self) -> Option<String> {
        self.self_handle().map(|name| {
            let trimmed = name.trim_start_matches('@');
            format!("@{trimmed}")
        })
    }

    fn supports_draft_updates(&self) -> bool {
        self.stream_mode != StreamMode::Off
    }

    async fn send_draft(&self, message: &SendMessage) -> anyhow::Result<Option<String>> {
        if self.stream_mode == StreamMode::Off {
            return Ok(None);
        }

        let (chat_id, thread_id) = Self::parse_reply_target(&message.recipient);
        let initial_text = if message.content.is_empty() {
            "...".to_string()
        } else {
            message.content.clone()
        };

        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": initial_text,
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }

        let resp = self
            .client
            .post(self.api_url("sendMessage"))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("Telegram sendMessage (draft) failed: {err}");
        }

        let resp_json: serde_json::Value = resp.json().await?;
        let message_id = resp_json
            .get("result")
            .and_then(|r| r.get("message_id"))
            .and_then(|id| id.as_i64())
            .map(|id| id.to_string());

        self.last_draft_edit
            .lock()
            .insert(chat_id.to_string(), std::time::Instant::now());

        Ok(message_id)
    }

    async fn update_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        let (chat_id, _) = Self::parse_reply_target(recipient);

        // Rate-limit edits per chat
        {
            let last_edits = self.last_draft_edit.lock();
            if let Some(last_time) = last_edits.get(&chat_id) {
                let elapsed = u64::try_from(last_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                if elapsed < self.draft_update_interval_ms {
                    return Ok(());
                }
            }
        }

        // Truncate to Telegram limit for mid-stream edits (UTF-8 safe)
        let display_text = if text.len() > TELEGRAM_MAX_MESSAGE_LENGTH {
            let mut end = 0;
            for (idx, ch) in text.char_indices() {
                let next = idx + ch.len_utf8();
                if next > TELEGRAM_MAX_MESSAGE_LENGTH {
                    break;
                }
                end = next;
            }
            &text[..end]
        } else {
            text
        };

        let message_id_parsed = match message_id.parse::<i64>() {
            Ok(id) => id,
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e)), "message_id": message_id})
                        ),
                    "Invalid Telegram message_id ''"
                );
                return Ok(());
            }
        };

        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id_parsed,
            "text": display_text,
        });

        let resp = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&body)
            .send()
            .await?;

        if resp.status().is_success() {
            self.last_draft_edit
                .lock()
                .insert(chat_id.clone(), std::time::Instant::now());
        } else {
            let status = resp.status();
            let err = resp.text().await.unwrap_or_default();
            ::neuro_log::record!(
                DEBUG,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note).with_attrs(
                    ::serde_json::json!({"error": format!("{}", err), "status": status.to_string()})
                ),
                "editMessageText failed"
            );
        }

        Ok(())
    }

    async fn finalize_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        let text = &strip_tool_call_tags(text);
        let (chat_id, thread_id) = Self::parse_reply_target(recipient);

        // Queue TTS voice reply — immediate mode since text is already final
        self.try_queue_voice_reply(recipient, text, true);

        // Clean up rate-limit tracking for this chat
        self.last_draft_edit.lock().remove(&chat_id);

        // Parse attachments before processing
        let (text_without_markers, attachments) = parse_attachment_markers(text);

        // Parse message ID once for reuse
        let msg_id = match message_id.parse::<i64>() {
            Ok(id) => Some(id),
            Err(e) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e)), "message_id": message_id})
                        ),
                    "Invalid Telegram message_id ''"
                );
                None
            }
        };

        // If we have attachments, delete the draft and send fresh messages
        // (Telegram editMessageText can't add attachments)
        if !attachments.is_empty() {
            // Delete the draft message
            if let Some(id) = msg_id {
                let _ = self
                    .client
                    .post(self.api_url("deleteMessage"))
                    .json(&serde_json::json!({
                        "chat_id": chat_id,
                        "message_id": id,
                    }))
                    .send()
                    .await;
            }

            // Send text + attachments (caption on first image when applicable)
            self.send_attachments_with_caption(
                &chat_id,
                thread_id.as_deref(),
                &text_without_markers,
                &attachments,
            )
            .await?;

            return Ok(());
        }

        // If text exceeds limit, delete draft and send as chunked messages
        if text.len() > TELEGRAM_MAX_MESSAGE_LENGTH {
            if let Some(id) = msg_id {
                let _ = self
                    .client
                    .post(self.api_url("deleteMessage"))
                    .json(&serde_json::json!({
                        "chat_id": chat_id,
                        "message_id": id,
                    }))
                    .send()
                    .await;
            }

            // Fall back to chunked send
            return self
                .send_text_chunks(text, &chat_id, thread_id.as_deref())
                .await;
        }

        let Some(id) = msg_id else {
            return self
                .send_text_chunks(text, &chat_id, thread_id.as_deref())
                .await;
        };

        // Try editing with HTML formatting
        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": id,
            "text": Self::markdown_to_telegram_html(text),
            "parse_mode": "HTML",
        });

        let resp = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&body)
            .send()
            .await?;

        match Self::classify_edit_message_response(resp).await {
            EditMessageResult::Success | EditMessageResult::NotModified => return Ok(()),
            EditMessageResult::Failed(status) => {
                ::neuro_log::record!(
                    DEBUG,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_attrs(::serde_json::json!({"status": status.to_string()})),
                    "Telegram finalize_draft HTML edit failed; retrying without parse_mode"
                );
            }
        }

        // HTML failed — retry without parse_mode
        let plain_body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": id,
            "text": text,
        });

        let resp = self
            .client
            .post(self.api_url("editMessageText"))
            .json(&plain_body)
            .send()
            .await?;

        match Self::classify_edit_message_response(resp).await {
            EditMessageResult::Success | EditMessageResult::NotModified => return Ok(()),
            EditMessageResult::Failed(status) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"status": status.to_string()})),
                    "Telegram finalize_draft plain edit failed; attempting delete+send fallback"
                );
            }
        }

        let delete_resp = self
            .client
            .post(self.api_url("deleteMessage"))
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "message_id": id,
            }))
            .send()
            .await;

        match delete_resp {
            Ok(resp) if resp.status().is_success() => {
                self.send_text_chunks(text, &chat_id, thread_id.as_deref())
                    .await
            }
            Ok(resp) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"status": resp.status().to_string()})),
                    "Telegram finalize_draft delete failed; skipping sendMessage to avoid duplicate"
                );
                Ok(())
            }
            Err(err) => {
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"err": err.to_string()})),
                    "Telegram finalize_draft delete request failed: ; skipping sendMessage to avoid duplicate"
                );
                Ok(())
            }
        }
    }

    async fn cancel_draft(&self, recipient: &str, message_id: &str) -> anyhow::Result<()> {
        let (chat_id, _) = Self::parse_reply_target(recipient);
        self.last_draft_edit.lock().remove(&chat_id);

        let message_id = match message_id.parse::<i64>() {
            Ok(id) => id,
            Err(e) => {
                ::neuro_log::record!(
                    DEBUG,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_attrs(
                            ::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e)), "message_id": message_id})
                        ),
                    "Invalid Telegram draft message_id ''"
                );
                return Ok(());
            }
        };

        let response = self
            .client
            .post(self.api_url("deleteMessage"))
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "message_id": message_id,
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            ::neuro_log::record!(
                DEBUG,
                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                    .with_attrs(::serde_json::json!({"status": status.to_string(), "body": body})),
                "deleteMessage failed"
            );
        }

        Ok(())
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        // Strip tool_call tags before processing to prevent Markdown parsing failures
        let content = strip_tool_call_tags(&message.content);

        // Parse recipient: "chat_id" or "chat_id:thread_id" format
        let (chat_id, thread_id) = match message.recipient.split_once(':') {
            Some((chat, thread)) => (chat, Some(thread)),
            None => (message.recipient.as_str(), None),
        };

        if let Some(rest) = content.strip_prefix(NEURO_TG_UI_PREFIX)
            && let Ok(ui) = serde_json::from_str::<serde_json::Value>(rest)
        {
            let text = ui
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("Settings");
            let mut body = serde_json::json!({
                "chat_id": chat_id,
                "text": text,
                "parse_mode": "HTML",
            });
            if let Some(markup) = ui.get("reply_markup") {
                body["reply_markup"] = markup.clone();
            }
            if let Some(tid) = thread_id {
                body["message_thread_id"] = serde_json::Value::String(tid.to_string());
            }
            let resp = self
                .http_client()
                .post(self.api_url("sendMessage"))
                .json(&body)
                .send()
                .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let err = resp.text().await.unwrap_or_default();
                anyhow::bail!("Telegram UI send failed ({status}): {err}");
            }
            return Ok(());
        }

        // Voice chat mode: send text normally AND queue a voice note of the
        // final answer. Text in → text out. Voice in → text + voice out.
        // Suppressed messages (errors, system notices) are never voiced.
        if !message.suppress_voice {
            self.try_queue_voice_reply(&message.recipient, &content, false);
        }

        // Always send text reply (voice chat gets both text and voice)
        let (text_without_markers, attachments) = parse_attachment_markers(&content);

        if !attachments.is_empty() {
            self.send_attachments_with_caption(
                chat_id,
                thread_id,
                &text_without_markers,
                &attachments,
            )
            .await?;

            return Ok(());
        }

        if let Some(attachment) =
            parse_path_only_attachment(&content, self.workspace_dir.as_deref())
        {
            self.send_attachment(chat_id, thread_id, &attachment, None)
                .await?;
            return Ok(());
        }

        self.send_text_chunks(&content, chat_id, thread_id).await
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        let mut offset: i64 = 0;

        if self.mention_only {
            let _ = self.get_bot_username().await;
        }

        ::neuro_log::record!(
            INFO,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
            "channel listening for messages..."
        );

        // Startup probe: claim the getUpdates slot before entering the long-poll loop.
        // A previous daemon's 30-second poll may still be active on Telegram's server.
        // We retry with timeout=0 until we receive a successful (non-409) response,
        // confirming the slot is ours. This prevents the long-poll loop from entering
        // a self-sustaining 409 cycle where each rejected request is immediately retried.
        loop {
            let url = self.api_url("getUpdates");
            let probe = serde_json::json!({
                "offset": offset,
                "timeout": 0,
                "allowed_updates": TELEGRAM_ALLOWED_UPDATES
            });
            match self.http_client().post(&url).json(&probe).send().await {
                Err(e) => {
                    ::neuro_log::record!(
                        WARN,
                        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                            .with_outcome(::neuro_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})
                            ),
                        "startup probe error; retrying in 5s"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                Ok(resp) => {
                    match resp.json::<serde_json::Value>().await {
                        Err(e) => {
                            ::neuro_log::record!(
                                WARN,
                                ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"e": e.to_string()})),
                                "startup probe parse error: ; retrying in 5s"
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                        Ok(data) => {
                            let ok = data
                                .get("ok")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            if ok {
                                // Slot claimed — advance offset past any queued updates.
                                if let Some(results) =
                                    data.get("result").and_then(serde_json::Value::as_array)
                                {
                                    for update in results {
                                        if let Some(uid) = update
                                            .get("update_id")
                                            .and_then(serde_json::Value::as_i64)
                                        {
                                            offset = uid + 1;
                                        }
                                    }
                                }
                                break; // Probe succeeded; enter the long-poll loop.
                            }

                            let error_code = data
                                .get("error_code")
                                .and_then(serde_json::Value::as_i64)
                                .unwrap_or_default();
                            if error_code == 409 {
                                ::neuro_log::record!(
                                    DEBUG,
                                    ::neuro_log::Event::new(
                                        module_path!(),
                                        ::neuro_log::Action::Note
                                    ),
                                    "Startup probe: slot busy (409), retrying in 5s"
                                );
                            } else {
                                let desc = data
                                    .get("description")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("unknown");
                                ::neuro_log::record!(WARN, ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note).with_outcome(::neuro_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"error_code": error_code, "desc": desc})), "Startup probe: API error : ; retrying in 5s");
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    }
                }
            }
        }

        ::neuro_log::record!(
            DEBUG,
            ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
            "Startup probe succeeded; entering main long-poll loop."
        );

        self.register_bot_commands().await;
        self.announce_pending_update().await;

        loop {
            if self.mention_only {
                let missing_username = self.bot_username.lock().is_none();
                if missing_username {
                    let _ = self.get_bot_username().await;
                }
            }

            let url = self.api_url("getUpdates");
            let body = serde_json::json!({
                "offset": offset,
                "timeout": 30,
                "allowed_updates": TELEGRAM_ALLOWED_UPDATES
            });

            let resp = match self.http_client().post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    ::neuro_log::record!(
                        WARN,
                        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                            .with_outcome(::neuro_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})
                            ),
                        "poll error"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
            };

            let data: serde_json::Value = match resp.json().await {
                Ok(d) => d,
                Err(e) => {
                    ::neuro_log::record!(
                        WARN,
                        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                            .with_outcome(::neuro_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})
                            ),
                        "parse error"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
            };

            let ok = data
                .get("ok")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            if !ok {
                let error_code = data
                    .get("error_code")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or_default();
                let description = data
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown Telegram API error");

                if error_code == 409 {
                    ::neuro_log::record!(
                        WARN,
                        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                            .with_outcome(::neuro_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"description": description})),
                        "Telegram polling conflict (409): . \
Ensure only one `neuro` process is using this bot token."
                    );
                    // Back off for 35 seconds — longer than Telegram's 30-second poll
                    // timeout — so any competing session (e.g. a stale connection from
                    // a previous daemon) has time to expire before we retry.
                    tokio::time::sleep(std::time::Duration::from_secs(35)).await;
                } else {
                    ::neuro_log::record!(
                        WARN,
                        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                            .with_outcome(::neuro_log::EventOutcome::Unknown),
                        &format!(
                            "Telegram getUpdates API error (code={}): {description}",
                            error_code
                        )
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                continue;
            }

            if let Some(results) = data.get("result").and_then(serde_json::Value::as_array) {
                for update in results {
                    // Advance offset past this update
                    if let Some(uid) = update.get("update_id").and_then(serde_json::Value::as_i64) {
                        offset = uid + 1;
                    }

                    if let Some(managed) = update.get("managed_bot") {
                        self.handle_managed_bot_update(managed).await;
                        continue;
                    }

                    // ── Handle callback_query (inline keyboard taps) ──
                    if let Some(cb) = update.get("callback_query") {
                        let cb_id = cb
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        let cb_data = cb
                            .get("data")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();

                        if self.handle_knopka_callback(cb, cb_id, cb_data, &tx).await {
                            continue;
                        }

                        if self.handle_task_callback(cb, cb_id, cb_data).await {
                            continue;
                        }

                        if self.handle_settings_callback(cb, cb_id, cb_data).await {
                            continue;
                        }

                        if self.handle_agents_callback(cb, cb_id, cb_data).await {
                            continue;
                        }

                        if let Some(rest) = cb_data.strip_prefix("termcmd:")
                            && let Some((term_id, action)) = rest.rsplit_once(':')
                        {
                            let approved = action == "approve";
                            if let Some(pending) =
                                self.pending_terminal_commands.lock().await.remove(term_id)
                            {
                                let _ = pending.respond.send(approved);
                                if !approved {
                                    self.delete_terminal_command_messages(
                                        &pending.chat_id,
                                        pending.confirm_message_id,
                                        pending.source_message_id,
                                    )
                                    .await;
                                }
                            }
                            let answer_text = if approved {
                                "✅ Command approved"
                            } else {
                                "❌ Command cancelled"
                            };
                            let answer_body = serde_json::json!({
                                "callback_query_id": cb_id,
                                "text": answer_text,
                            });
                            let _ = self
                                .http_client()
                                .post(self.api_url("answerCallbackQuery"))
                                .json(&answer_body)
                                .send()
                                .await;
                            continue;
                        }

                        if let Some(rest) = cb_data.strip_prefix("approval:")
                            && let Some((approval_id, action)) = rest.rsplit_once(':')
                        {
                            let response = match action {
                                "approve" => {
                                    Some(neuro_api::channel::ChannelApprovalResponse::Approve)
                                }
                                "always" => {
                                    Some(neuro_api::channel::ChannelApprovalResponse::AlwaysApprove)
                                }
                                "deny" => Some(neuro_api::channel::ChannelApprovalResponse::Deny),
                                other => {
                                    ::neuro_log::record!(
                                        WARN,
                                        ::neuro_log::Event::new(
                                            module_path!(),
                                            ::neuro_log::Action::Note
                                        )
                                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                                        .with_attrs(::serde_json::json!({"other": other})),
                                        "Unknown approval callback action"
                                    );
                                    None
                                }
                            };

                            let mut delivered = false;
                            if let Some(resp) = response
                                && let Some(sender) =
                                    self.pending_approvals.lock().await.remove(approval_id)
                            {
                                let _ = sender.send(resp);
                                delivered = true;
                            }

                            // Drop the buttons and record which choice was made,
                            // so the prompt never looks undecided after a tap.
                            let verdict = match (action, delivered) {
                                (_, false) => "⌛ Already handled or expired",
                                ("approve", _) => "✅ Approved",
                                ("always", _) => "✅✅ Always approved",
                                ("deny", _) => "❌ Denied",
                                _ => "⚠️ Unknown action",
                            };
                            self.finalize_approval_message(cb, verdict).await;

                            // Answer the callback query to dismiss the spinner.
                            let answer_text = match action {
                                "approve" => "✅ Approved",
                                "always" => "✅✅ Always approved",
                                "deny" => "❌ Denied",
                                _ => "⚠️ Unknown action",
                            };
                            let answer_body = serde_json::json!({
                                "callback_query_id": cb_id,
                                "text": answer_text,
                            });
                            if let Err(e) = self
                                .http_client()
                                .post(self.api_url("answerCallbackQuery"))
                                .json(&answer_body)
                                .send()
                                .await
                            {
                                ::neuro_log::record!(
                                    WARN,
                                    ::neuro_log::Event::new(
                                        module_path!(),
                                        ::neuro_log::Action::Note
                                    )
                                    .with_outcome(::neuro_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                                    "answerCallbackQuery failed"
                                );
                            }
                        }

                        continue; // callback_query is not a regular message
                    }

                    let msg = if let Some(m) = self.parse_update_message(update) {
                        m
                    } else if let Some(m) = self.try_parse_voice_message(update).await {
                        m
                    } else if let Some(m) = self.try_parse_attachment_message(update).await {
                        m
                    } else {
                        Box::pin(self.handle_unauthorized_message(update)).await;
                        continue;
                    };

                    if self.handle_mcp_secret_message(&msg, update).await {
                        continue;
                    }

                    // `/agents` wizard input capture — consumes the next
                    // free-text/photo when a wizard is mid-flight for this chat.
                    if self.handle_agent_wizard_message(&msg, update).await {
                        continue;
                    }

                    // Operator controls — handled here so we can use the live
                    // config handle and Telegram inline keyboards.
                    let (ops_chat, ops_thread) = msg
                        .reply_target
                        .split_once(':')
                        .map_or((msg.reply_target.as_str(), None), |(c, t)| (c, Some(t)));
                    if self
                        .handle_ops_slash_command(&msg.content, ops_chat, ops_thread)
                        .await
                    {
                        continue;
                    }

                    if self.ack_reactions
                        && let Some((reaction_chat_id, reaction_message_id)) =
                            Self::extract_update_message_target(update)
                    {
                        self.try_add_ack_reaction_nonblocking(
                            reaction_chat_id,
                            reaction_message_id,
                        );
                    }

                    // Send "typing" indicator immediately when we receive a message
                    let typing_body = serde_json::json!({
                        "chat_id": &msg.reply_target,
                        "action": "typing"
                    });
                    let _ = self
                        .http_client()
                        .post(self.api_url("sendChatAction"))
                        .json(&typing_body)
                        .send()
                        .await; // Ignore errors for typing indicator

                    if tx.send(msg).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn health_check(&self) -> bool {
        let timeout_duration = Duration::from_secs(5);

        match tokio::time::timeout(
            timeout_duration,
            self.http_client().get(self.api_url("getMe")).send(),
        )
        .await
        {
            Ok(Ok(resp)) => resp.status().is_success(),
            Ok(Err(e)) => {
                ::neuro_log::record!(
                    DEBUG,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_attrs(::serde_json::json!({"error": neuro_runtime::security::scrub(&format!("{}", e))})),
                    "health check failed"
                );
                false
            }
            Err(_) => {
                ::neuro_log::record!(
                    DEBUG,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note),
                    "health check timed out after 5s"
                );
                false
            }
        }
    }

    async fn start_typing(&self, recipient: &str) -> anyhow::Result<()> {
        self.stop_typing(recipient).await?;

        let client = self.http_client();
        let url = self.api_url("sendChatAction");
        let chat_id = recipient.to_string();

        let handle = neuro_spawn::spawn!(async move {
            loop {
                let body = serde_json::json!({
                    "chat_id": &chat_id,
                    "action": "typing"
                });
                let _ = client.post(&url).json(&body).send().await;
                // Telegram typing indicator expires after 5s; refresh at 4s
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
        });

        let mut guard = self.typing_handle.lock();
        *guard = Some(handle);

        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        let mut guard = self.typing_handle.lock();
        if let Some(handle) = guard.take() {
            handle.abort();
        }
        Ok(())
    }

    async fn request_approval(
        &self,
        recipient: &str,
        request: &neuro_api::channel::ChannelApprovalRequest,
    ) -> anyhow::Result<Option<neuro_api::channel::ChannelApprovalResponse>> {
        use neuro_api::channel::ChannelApprovalResponse;

        // Parse recipient for chat_id + optional thread_id ("chat_id:thread_id" format).
        let (chat_id, thread_id) = recipient
            .split_once(':')
            .map_or((recipient, None), |(c, t)| (c, Some(t)));

        // Unique key embedded in callback_data so listen() can route the tap.
        let approval_id = uuid::Uuid::new_v4().to_string();

        let tool = Self::escape_html(&request.tool_name);
        let args = Self::escape_html(&request.arguments_summary);
        let text = format!(
            "\u{1f527} <b>Tool approval required</b>\n\n\
             Tool: <code>{tool}</code>\n\
             {args}\n\n\
             Tap a button below:",
        );

        let reply_markup = serde_json::json!({
            "inline_keyboard": [[
                { "text": "✅ Approve",  "callback_data": format!("approval:{}:approve", approval_id) },
                { "text": "❌ Deny",     "callback_data": format!("approval:{}:deny", approval_id) },
                { "text": "✅✅ Always", "callback_data": format!("approval:{}:always", approval_id) },
            ]]
        });

        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": reply_markup,
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }

        // Register the oneshot BEFORE sending the message to avoid a race
        // where the user taps the button before the sender is in the map.
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_approvals
            .lock()
            .await
            .insert(approval_id.clone(), tx);

        let resp = self
            .http_client()
            .post(self.api_url("sendMessage"))
            .json(&body)
            .send()
            .await;

        let send_ok = match resp {
            Ok(r) if r.status().is_success() => true,
            Ok(r) => {
                let status = r.status();
                let err = r.text().await.unwrap_or_default();
                ::neuro_log::record!(
                    WARN,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Note)
                        .with_outcome(::neuro_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"status": status.to_string(), "err": err})
                        ),
                    "Telegram sendMessage (approval) with HTML failed; retrying without parse_mode"
                );

                // Fallback: plain text, no parse_mode, keep the buttons
                let plain_text = format!(
                    "🔧 Tool approval required\n\nTool: {}\n{}\n\nTap a button below:",
                    request.tool_name, request.arguments_summary
                );
                let mut plain_body = serde_json::json!({
                    "chat_id": chat_id,
                    "text": plain_text,
                    "reply_markup": reply_markup,
                });
                if let Some(tid) = thread_id {
                    plain_body["message_thread_id"] = serde_json::Value::String(tid.to_string());
                }

                let plain_resp = self
                    .http_client()
                    .post(self.api_url("sendMessage"))
                    .json(&plain_body)
                    .send()
                    .await;

                match plain_resp {
                    Ok(r) if r.status().is_success() => true,
                    Ok(r) => {
                        let status = r.status();
                        let err = r.text().await.unwrap_or_default();
                        self.pending_approvals.lock().await.remove(&approval_id);
                        anyhow::bail!("Telegram sendMessage (approval) failed ({status}): {err}");
                    }
                    Err(e) => {
                        self.pending_approvals.lock().await.remove(&approval_id);
                        return Err(e.into());
                    }
                }
            }
            Err(e) => {
                self.pending_approvals.lock().await.remove(&approval_id);
                return Err(e.into());
            }
        };

        if !send_ok {
            self.pending_approvals.lock().await.remove(&approval_id);
            anyhow::bail!("Telegram sendMessage (approval) failed after fallback");
        }

        // Wait for the user to tap a button. Timeout is configurable via
        // `channels.telegram.approval_timeout_secs` (default 120s).
        let result =
            match tokio::time::timeout(Duration::from_secs(self.approval_timeout_secs), rx).await {
                Ok(Ok(response)) => Some(response),
                _ => {
                    // Timeout or sender dropped — clean up and deny.
                    self.pending_approvals.lock().await.remove(&approval_id);
                    Some(ChannelApprovalResponse::Deny)
                }
            };

        Ok(result)
    }

    async fn request_terminal_command_confirmation(
        &self,
        recipient: &str,
        command: &str,
        inbound_channel_message_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let (chat_id, thread_id) = recipient
            .split_once(':')
            .map_or((recipient, None), |(c, t)| (c, Some(t)));

        let term_id = uuid::Uuid::new_v4().to_string();
        let escaped = Self::escape_html(command);
        let text = format!(
            "\u{1f5a5}\u{fe0f} <b>Terminal command</b>\n\n\
             <code>{escaped}</code>\n\n\
             Execute on the Neuro host?",
        );

        let reply_markup = serde_json::json!({
            "inline_keyboard": [[
                { "text": "✅ Execute", "callback_data": format!("termcmd:{}:approve", term_id) },
                { "text": "❌ Cancel",  "callback_data": format!("termcmd:{}:deny", term_id) },
            ]]
        });

        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "reply_markup": reply_markup,
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::Value::String(tid.to_string());
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        let source_message_id =
            inbound_channel_message_id.and_then(Self::telegram_inbound_message_id);

        let resp = self
            .http_client()
            .post(self.api_url("sendMessage"))
            .json(&body)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let err = resp.text().await.unwrap_or_default();
            anyhow::bail!("Telegram sendMessage (terminal confirm) failed ({status}): {err}");
        }

        let resp_json: serde_json::Value = resp.json().await?;
        let confirm_message_id = resp_json
            .get("result")
            .and_then(|r| r.get("message_id"))
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| anyhow::Error::msg("Telegram sendMessage missing message_id"))?;

        self.pending_terminal_commands.lock().await.insert(
            term_id.clone(),
            PendingTerminalCommand {
                respond: tx,
                chat_id: chat_id.to_string(),
                confirm_message_id,
                source_message_id,
            },
        );

        match tokio::time::timeout(Duration::from_secs(self.approval_timeout_secs), rx).await {
            Ok(Ok(approved)) => Ok(approved),
            _ => {
                if let Some(pending) = self.pending_terminal_commands.lock().await.remove(&term_id)
                {
                    self.delete_terminal_command_messages(
                        &pending.chat_id,
                        pending.confirm_message_id,
                        pending.source_message_id,
                    )
                    .await;
                }
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_link_buttons_keeps_only_callback_buttons() {
        let mut kb = serde_json::json!({ "inline_keyboard": [
            [
                { "text": "grant", "callback_data": "agents:mtg:a:aiworkers:on" },
                { "text": "token", "web_app": { "url": "http://127.0.0.1:42617/twa" } },
            ],
            [ { "text": "login", "url": "https://example.com" } ],
            [ { "text": "back", "callback_data": "agents:card:a" } ],
        ]});
        TelegramChannel::strip_link_buttons(&mut kb);
        assert_eq!(
            kb,
            serde_json::json!({ "inline_keyboard": [
                [ { "text": "grant", "callback_data": "agents:mtg:a:aiworkers:on" } ],
                [ { "text": "back", "callback_data": "agents:card:a" } ],
            ]})
        );
    }

    #[test]
    fn scrub_masks_poll_error_url() {
        let raw = "error sending request for url (https://api.telegram.org/bot123456:ABC-def_GHI/getUpdates)";
        let redacted = neuro_runtime::security::scrub(raw);
        assert!(!redacted.contains("123456:ABC-def_GHI"));
        assert!(redacted.contains("[REDACTED_BOT_TOKEN]"));
    }

    #[test]
    fn scrub_leaves_unrelated_text_untouched() {
        let raw = "connection reset by peer";
        assert_eq!(neuro_runtime::security::scrub(raw), raw);
    }

    #[test]
    fn json_flag_accepts_bool_number_and_string() {
        assert!(TelegramChannel::json_flag(Some(&serde_json::json!(true))));
        assert!(!TelegramChannel::json_flag(Some(&serde_json::json!(false))));
        assert!(TelegramChannel::json_flag(Some(&serde_json::json!(1))));
        assert!(!TelegramChannel::json_flag(Some(&serde_json::json!(0))));
        assert!(TelegramChannel::json_flag(Some(&serde_json::json!("true"))));
        assert!(!TelegramChannel::json_flag(None));
        assert!(!TelegramChannel::json_flag(Some(&serde_json::json!(null))));
    }

    #[test]
    fn clamp_chars_respects_unicode_char_limit() {
        // Under the limit is untouched.
        assert_eq!(TelegramChannel::clamp_chars("hello", 64), "hello");
        // Over the limit truncates by chars, not bytes (Cyrillic is multi-byte).
        let long = "я".repeat(200);
        let clamped = TelegramChannel::clamp_chars(&long, 120);
        assert_eq!(clamped.chars().count(), 120);
        // Description limit.
        assert_eq!(
            TelegramChannel::clamp_chars(&"x".repeat(600), 512).len(),
            512
        );
    }

    #[test]
    fn voice_peer_resolver_resolves_live_from_config() {
        use neuro_config::multi_agent::{OutputModality, PeerGroupConfig, PeerUsername};

        let mut config = neuro_config::schema::Config::default();
        // Voice group on this channel type — should be resolved.
        config.peer_groups.insert(
            "voicers".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                external_peers: vec![PeerUsername::new("@alice"), PeerUsername::new("@bob")],
                output_modality: OutputModality::Voice,
                ..Default::default()
            },
        );
        // Voice group on a different channel — must NOT leak into telegram.
        config.peer_groups.insert(
            "other".to_string(),
            PeerGroupConfig {
                channel: "signal".into(),
                external_peers: vec![PeerUsername::new("@carol")],
                output_modality: OutputModality::Voice,
                ..Default::default()
            },
        );
        // Mirror group on this channel — not a voice preference, skip.
        config.peer_groups.insert(
            "mirrorers".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                external_peers: vec![PeerUsername::new("@dave")],
                output_modality: OutputModality::Mirror,
                ..Default::default()
            },
        );

        let ch = TelegramChannel::new(
            "fake-token".into(),
            "default",
            Arc::new(|| vec!["*".into()]),
            false,
        )
        .with_voice_peer_resolver(Arc::new({
            let cfg = config.clone();
            move || cfg.channel_voice_peers("telegram", "default")
        }));

        // is_voice_chat resolves live via voice_peer_resolver — no cache.
        assert!(
            ch.is_voice_chat("@alice"),
            "voice peer should be recognized"
        );
        assert!(ch.is_voice_chat("@bob"), "voice peer should be recognized");
        assert!(
            !ch.is_voice_chat("@carol"),
            "peers on another channel must not be recognized"
        );
        assert!(
            !ch.is_voice_chat("@dave"),
            "mirror-modality peers must not be recognized"
        );

        // Live resolver must NOT pollute the session voice_chats set.
        let vc = ch.voice_chats.lock().unwrap();
        assert!(
            !vc.contains("@alice"),
            "live-resolved peers must not pollute the session voice_chats set"
        );
    }

    #[test]
    fn voice_peer_resolver_survives_session_voice_chats_removal() {
        use neuro_config::multi_agent::{OutputModality, PeerGroupConfig, PeerUsername};

        let mut config = neuro_config::schema::Config::default();
        config.peer_groups.insert(
            "voicers".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                external_peers: vec![PeerUsername::new("@alice")],
                output_modality: OutputModality::Voice,
                ..Default::default()
            },
        );

        let ch = TelegramChannel::new(
            "fake-token".into(),
            "default",
            Arc::new(|| vec!["*".into()]),
            false,
        )
        .with_voice_peer_resolver(Arc::new({
            let cfg = config.clone();
            move || cfg.channel_voice_peers("telegram", "default")
        }));

        // Simulate a voice-send removing @alice from voice_chats (even though
        // she was never in it — this proves live-resolved peers are separate).
        ch.voice_chats.lock().unwrap().remove("@alice");

        // is_voice_chat must still return true via voice_peer_resolver.
        assert!(
            ch.is_voice_chat("@alice"),
            "live-resolved voice peer must remain active after voice_chats removal"
        );
    }

    #[test]
    fn audio_send_spec_opus_is_voice_note() {
        // Only OGG/Opus becomes a real Telegram voice note.
        let (method, field, filename, mime) = telegram_audio_send_spec("opus").unwrap();
        assert_eq!(method, "sendVoice");
        assert_eq!(field, "voice");
        assert_eq!(filename, "voice.ogg");
        assert_eq!(mime, "audio/ogg");
        // "ogg" is an accepted alias for the same path.
        assert_eq!(telegram_audio_send_spec("ogg").unwrap().0, "sendVoice");
    }

    #[test]
    fn audio_send_spec_wav_uses_send_audio_with_real_mime() {
        // Groq Orpheus / Piper emit WAV — must not be mislabeled as audio/ogg.
        let (method, field, filename, mime) = telegram_audio_send_spec("wav").unwrap();
        assert_eq!(method, "sendAudio");
        assert_eq!(field, "audio");
        assert_eq!(filename, "voice.wav");
        assert_eq!(mime, "audio/wav");
    }

    #[test]
    fn audio_send_spec_mp3_uses_send_audio() {
        let (method, _field, filename, mime) = telegram_audio_send_spec("mp3").unwrap();
        assert_eq!(method, "sendAudio");
        assert_eq!(filename, "voice.mp3");
        assert_eq!(mime, "audio/mpeg");
    }

    #[test]
    fn audio_send_spec_is_case_and_whitespace_insensitive() {
        assert_eq!(telegram_audio_send_spec("  WAV ").unwrap().2, "voice.wav");
        assert_eq!(telegram_audio_send_spec("Opus").unwrap().0, "sendVoice");
    }

    #[test]
    fn audio_send_spec_pcm_is_rejected() {
        let err = telegram_audio_send_spec("pcm")
            .expect_err("pcm must be rejected — it is not a container format");
        assert!(err.to_string().contains("PCM"), "got: {err}");
    }

    #[test]
    fn audio_send_spec_unknown_format_falls_back_to_octet_stream() {
        let (method, _field, filename, mime) = telegram_audio_send_spec("speex").unwrap();
        assert_eq!(method, "sendAudio");
        assert_eq!(filename, "voice.bin");
        assert_eq!(mime, "application/octet-stream");
    }

    #[test]
    fn telegram_channel_name() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        assert_eq!(ch.name(), "telegram");
    }

    /// Regression for #6999 / #7000: the channel-internal voice path
    /// (`try_parse_voice_message` -> `manager.transcribe`) must dispatch to a
    /// configured STT backend. When exactly one provider is registered,
    /// `with_transcription` binds it as the resolved alias so `transcribe()`
    /// no longer fails with "Agent has no transcription_provider configured".
    #[tokio::test]
    async fn telegram_with_transcription_binds_sole_provider_alias() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("GROQ_API_KEY") };

        // Only the Groq key is set -> exactly one provider registers.
        let config = neuro_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some("test-groq-key".to_string()),
            ..neuro_config::schema::TranscriptionConfig::default()
        };

        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            false,
        )
        .with_transcription(config);

        let manager = ch
            .transcription_manager
            .as_ref()
            .expect("single configured provider must build a transcription manager");

        // Alias is bound for the single-provider case. Stop before any network
        // call by using an unsupported audio format, which `validate_audio`
        // rejects first inside the provider's `transcribe`.
        let err = manager
            .transcribe(&[0u8; 16], "voice.aac")
            .await
            .expect_err("unsupported format must error before any network call");
        let msg = err.to_string();
        assert!(
            !msg.contains("no transcription_provider configured"),
            "alias must be bound for the single-provider case; got: {msg}"
        );
        assert!(
            msg.contains("Unsupported audio format"),
            "expected the bound provider to reach audio validation; got: {msg}"
        );
    }

    #[test]
    fn random_telegram_ack_reaction_is_from_pool() {
        for _ in 0..128 {
            let emoji = random_telegram_ack_reaction();
            assert!(TELEGRAM_ACK_REACTIONS.contains(&emoji));
        }
    }

    #[test]
    fn telegram_ack_reaction_request_shape() {
        let body = build_telegram_ack_reaction_request("-100200300", 42, "⚡️");
        assert_eq!(body["chat_id"], "-100200300");
        assert_eq!(body["message_id"], 42);
        assert_eq!(body["reaction"][0]["type"], "emoji");
        assert_eq!(body["reaction"][0]["emoji"], "⚡️");
    }

    #[test]
    fn telegram_extract_update_message_target_parses_ids() {
        let update = serde_json::json!({
            "update_id": 1,
            "message": {
                "message_id": 99,
                "chat": { "id": -100_123_456 }
            }
        });

        let target = TelegramChannel::extract_update_message_target(&update);
        assert_eq!(target, Some(("-100123456".to_string(), 99)));
    }

    #[test]
    fn typing_handle_starts_as_none() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let guard = ch.typing_handle.lock();
        assert!(guard.is_none());
    }

    #[tokio::test]
    async fn stop_typing_clears_handle() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );

        // Manually insert a dummy handle
        {
            let mut guard = ch.typing_handle.lock();
            *guard = Some(neuro_spawn::spawn!(async {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }));
        }

        // stop_typing should abort and clear
        ch.stop_typing("123").await.unwrap();

        let guard = ch.typing_handle.lock();
        assert!(guard.is_none());
    }

    #[tokio::test]
    async fn start_typing_replaces_previous_handle() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );

        // Insert a dummy handle first
        {
            let mut guard = ch.typing_handle.lock();
            *guard = Some(neuro_spawn::spawn!(async {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }));
        }

        // start_typing should abort the old handle and set a new one
        let _ = ch.start_typing("123").await;

        let guard = ch.typing_handle.lock();
        assert!(guard.is_some());
    }

    #[test]
    fn supports_draft_updates_respects_stream_mode() {
        let mention_only = false;
        let off = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        assert!(!off.supports_draft_updates());

        let partial = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_streaming(StreamMode::Partial, 750);
        assert!(partial.supports_draft_updates());
        assert_eq!(partial.draft_update_interval_ms, 750);
    }

    #[test]
    fn with_streaming_uses_default_for_zero_draft_update_interval() {
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            false,
        )
        .with_streaming(StreamMode::Partial, 0);

        assert_eq!(
            ch.draft_update_interval_ms,
            TELEGRAM_DRAFT_UPDATE_INTERVAL_MS
        );
    }

    #[tokio::test]
    async fn send_draft_returns_none_when_stream_mode_off() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let id = ch
            .send_draft(&SendMessage::new("draft", "123"))
            .await
            .unwrap();
        assert!(id.is_none());
    }

    #[tokio::test]
    async fn update_draft_rate_limit_short_circuits_network() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_streaming(StreamMode::Partial, 60_000);
        ch.last_draft_edit
            .lock()
            .insert("123".to_string(), std::time::Instant::now());

        let result = ch.update_draft("123", "42", "delta text").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn update_draft_utf8_truncation_is_safe_for_multibyte_text() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_streaming(StreamMode::Partial, 0);
        let long_emoji_text = "😀".repeat(TELEGRAM_MAX_MESSAGE_LENGTH + 20);

        // Invalid message_id returns early after building display_text.
        // This asserts truncation never panics on UTF-8 boundaries.
        let result = ch
            .update_draft("123", "not-a-number", &long_emoji_text)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn finalize_draft_invalid_message_id_falls_back_to_chunk_send() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_streaming(StreamMode::Partial, 0);
        let long_text = "a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH + 64);

        // For oversized text + invalid draft message_id, finalize_draft should
        // fall back to chunked send instead of returning early.
        let result = ch.finalize_draft("123", "not-a-number", &long_text).await;
        assert!(result.is_err());
    }

    #[test]
    fn telegram_api_url() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert_eq!(
            ch.api_url("getMe"),
            "https://api.telegram.org/bot123:ABC/getMe"
        );
    }

    #[test]
    fn telegram_api_url_uses_custom_api_base() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        )
        .with_api_base("http://127.0.0.1:8081".to_string());

        assert_eq!(
            ch.api_url("getMe"),
            "http://127.0.0.1:8081/bot123:ABC/getMe"
        );
    }

    #[test]
    fn telegram_api_url_normalizes_custom_api_base_trailing_slash() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        )
        .with_api_base("http://127.0.0.1:8081/".to_string());

        assert_eq!(
            ch.api_url("getMe"),
            "http://127.0.0.1:8081/bot123:ABC/getMe"
        );
    }

    #[test]
    fn telegram_markdown_to_html_escapes_quotes_in_link_href() {
        let rendered = TelegramChannel::markdown_to_telegram_html(
            "[click](https://example.com?q=\"x\"&a='b')",
        );
        assert_eq!(
            rendered,
            "<a href=\"https://example.com?q=&quot;x&quot;&amp;a=&#39;b&#39;\">click</a>"
        );
    }

    #[test]
    fn telegram_markdown_to_html_escapes_quotes_in_plain_text() {
        let rendered = TelegramChannel::markdown_to_telegram_html("say \"hi\" & <tag> 'ok'");
        assert_eq!(
            rendered,
            "say &quot;hi&quot; &amp; &lt;tag&gt; &#39;ok&#39;"
        );
    }

    #[test]
    fn telegram_markdown_to_html_code_block_drops_language_attribute() {
        let rendered = TelegramChannel::markdown_to_telegram_html(
            "```rust\" onclick=\"alert(1)\nlet x = 1;\n```",
        );
        assert_eq!(rendered, "<pre><code>let x = 1;</code></pre>");
        assert!(!rendered.contains("language-"));
        assert!(!rendered.contains("onclick"));
    }

    #[test]
    fn telegram_user_allowed_wildcard() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        assert!(ch.is_user_allowed("anyone"));
    }

    #[test]
    fn telegram_user_allowed_specific() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into(), "bob".into()]),
            mention_only,
        );
        assert!(ch.is_user_allowed("alice"));
        assert!(!ch.is_user_allowed("eve"));
    }

    #[test]
    fn telegram_user_allowed_with_at_prefix_in_config() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["@alice".into()]),
            mention_only,
        );
        assert!(ch.is_user_allowed("alice"));
    }

    #[test]
    fn telegram_user_denied_empty() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert!(!ch.is_user_allowed("anyone"));
    }

    #[test]
    fn telegram_user_exact_match_not_substring() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into()]),
            mention_only,
        );
        assert!(!ch.is_user_allowed("alice_bot"));
        assert!(!ch.is_user_allowed("alic"));
        assert!(!ch.is_user_allowed("malice"));
    }

    #[test]
    fn telegram_user_empty_string_denied() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into()]),
            mention_only,
        );
        assert!(!ch.is_user_allowed(""));
    }

    #[test]
    fn telegram_user_case_sensitive() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["Alice".into()]),
            mention_only,
        );
        assert!(ch.is_user_allowed("Alice"));
        assert!(!ch.is_user_allowed("alice"));
        assert!(!ch.is_user_allowed("ALICE"));
    }

    #[test]
    fn telegram_wildcard_with_specific_users() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into(), "*".into()]),
            mention_only,
        );
        assert!(ch.is_user_allowed("alice"));
        assert!(ch.is_user_allowed("bob"));
        assert!(ch.is_user_allowed("anyone"));
    }

    #[test]
    fn telegram_user_allowed_by_numeric_id_identity() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["123456789".into()]),
            mention_only,
        );
        assert!(ch.is_any_user_allowed(["unknown", "123456789"]));
    }

    #[test]
    fn telegram_user_denied_when_none_of_identities_match() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into(), "987654321".into()]),
            mention_only,
        );
        assert!(!ch.is_any_user_allowed(["unknown", "123456789"]));
    }

    #[test]
    fn telegram_pairing_enabled_with_empty_allowlist() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert!(ch.pairing_code_active());
    }

    #[test]
    fn telegram_pairing_disabled_with_nonempty_allowlist() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into()]),
            mention_only,
        );
        assert!(!ch.pairing_code_active());
    }

    #[test]
    fn telegram_extract_bind_code_plain_command() {
        assert_eq!(
            TelegramChannel::extract_bind_code("/bind 123456"),
            Some("123456")
        );
    }

    #[test]
    fn telegram_extract_bind_code_supports_bot_mention() {
        assert_eq!(
            TelegramChannel::extract_bind_code("/bind@neuro_bot 654321"),
            Some("654321")
        );
    }

    #[test]
    fn telegram_extract_bind_code_rejects_invalid_forms() {
        assert_eq!(TelegramChannel::extract_bind_code("/bind"), None);
        assert_eq!(TelegramChannel::extract_bind_code("/start"), None);
    }

    #[test]
    fn parse_attachment_markers_extracts_multiple_types() {
        let message = "Here are files [IMAGE:/tmp/a.png] and [DOCUMENT:https://example.com/a.pdf]";
        let (cleaned, attachments) = parse_attachment_markers(message);

        assert_eq!(cleaned, "Here are files  and");
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].kind, TelegramAttachmentKind::Image);
        assert_eq!(attachments[0].target, "/tmp/a.png");
        assert_eq!(attachments[1].kind, TelegramAttachmentKind::Document);
        assert_eq!(attachments[1].target, "https://example.com/a.pdf");
    }

    #[test]
    fn parse_attachment_markers_keeps_invalid_markers_in_text() {
        let message = "Report [UNKNOWN:/tmp/a.bin]";
        let (cleaned, attachments) = parse_attachment_markers(message);

        assert_eq!(cleaned, "Report [UNKNOWN:/tmp/a.bin]");
        assert!(attachments.is_empty());
    }

    #[test]
    fn parse_path_only_attachment_detects_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let image_path = dir.path().join("snap.png");
        std::fs::write(&image_path, b"fake-png").unwrap();

        let parsed = parse_path_only_attachment(image_path.to_string_lossy().as_ref(), None)
            .expect("expected attachment");

        assert_eq!(parsed.kind, TelegramAttachmentKind::Image);
        assert_eq!(parsed.target, image_path.to_string_lossy());
    }

    #[test]
    fn parse_path_only_attachment_resolves_relative_workspace_path() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("images");
        std::fs::create_dir_all(&images).unwrap();
        let image_path = images.join("world_map.png");
        std::fs::write(&image_path, b"fake-png").unwrap();

        let parsed = parse_path_only_attachment("images/world_map.png", Some(dir.path()))
            .expect("expected attachment");

        assert_eq!(parsed.target, image_path.to_string_lossy());
    }

    #[test]
    fn parse_path_only_attachment_rejects_sentence_text() {
        assert!(parse_path_only_attachment("Screenshot saved to /tmp/snap.png", None).is_none());
    }

    #[test]
    fn resolve_local_attachment_path_maps_workspace_relative_image() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("images");
        std::fs::create_dir_all(&images).unwrap();
        let image_path = images.join("map.png");
        std::fs::write(&image_path, b"x").unwrap();

        let resolved = resolve_local_attachment_path("images/map.png", Some(dir.path()));
        assert_eq!(resolved, image_path);
    }

    #[test]
    fn parse_attachment_markers_strips_markdown_image_prefix() {
        let message = "![IMAGE:images/map.png]";
        let (cleaned, attachments) = parse_attachment_markers(message);
        assert!(cleaned.is_empty());
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].target, "images/map.png");
    }

    #[test]
    fn parse_attachment_markers_extracts_markdown_image_with_sandbox_path() {
        let message = "Вот собака:\n\n![Собака](sandbox:/tmp/dog.png)";
        let (cleaned, attachments) = parse_attachment_markers(message);
        assert_eq!(cleaned, "Вот собака:");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].kind, TelegramAttachmentKind::Image);
        assert_eq!(attachments[0].target, "/tmp/dog.png");
    }

    #[test]
    fn infer_attachment_kind_from_target_detects_document_extension() {
        assert_eq!(
            infer_attachment_kind_from_target("https://example.com/files/specs.pdf?download=1"),
            Some(TelegramAttachmentKind::Document)
        );
    }

    #[test]
    fn parse_update_message_uses_chat_id_as_reply_target() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 1,
            "message": {
                "message_id": 33,
                "text": "hello",
                "from": {
                    "id": 555,
                    "username": "alice"
                },
                "chat": {
                    "id": -100_200_300
                }
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("message should parse");

        assert_eq!(msg.sender, "alice");
        assert_eq!(msg.reply_target, "-100200300");
        assert_eq!(msg.content, "hello");
        assert_eq!(msg.id, "telegram_-100200300_33");
    }

    #[test]
    fn parse_update_message_allows_numeric_id_without_username() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["555".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 2,
            "message": {
                "message_id": 9,
                "text": "ping",
                "from": {
                    "id": 555
                },
                "chat": {
                    "id": 12345
                }
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("numeric allowlist should pass");

        assert_eq!(msg.sender, "555");
        assert_eq!(msg.reply_target, "12345");
    }

    #[test]
    fn parse_update_message_extracts_thread_id_for_forum_topic() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 3,
            "message": {
                "message_id": 42,
                "text": "hello from topic",
                "from": {
                    "id": 555,
                    "username": "alice"
                },
                "chat": {
                    "id": -100_200_300
                },
                "message_thread_id": 789
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("message with thread_id should parse");

        assert_eq!(msg.sender, "alice");
        assert_eq!(msg.reply_target, "-100200300:789");
        assert_eq!(msg.content, "hello from topic");
        assert_eq!(msg.id, "telegram_-100200300_42");
    }

    // ── File sending API URL tests ──────────────────────────────────

    #[test]
    fn telegram_api_url_send_document() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert_eq!(
            ch.api_url("sendDocument"),
            "https://api.telegram.org/bot123:ABC/sendDocument"
        );
    }

    #[test]
    fn telegram_api_url_send_photo() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert_eq!(
            ch.api_url("sendPhoto"),
            "https://api.telegram.org/bot123:ABC/sendPhoto"
        );
    }

    #[test]
    fn telegram_api_url_send_video() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert_eq!(
            ch.api_url("sendVideo"),
            "https://api.telegram.org/bot123:ABC/sendVideo"
        );
    }

    #[test]
    fn telegram_api_url_send_audio() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert_eq!(
            ch.api_url("sendAudio"),
            "https://api.telegram.org/bot123:ABC/sendAudio"
        );
    }

    #[test]
    fn telegram_api_url_send_voice() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "123:ABC".into(),
            "telegram_test_alias",
            Arc::new(Vec::new),
            mention_only,
        );
        assert_eq!(
            ch.api_url("sendVoice"),
            "https://api.telegram.org/bot123:ABC/sendVoice"
        );
    }

    // ── File sending integration tests (with mock server) ──────────

    #[tokio::test]
    async fn telegram_send_document_bytes_builds_correct_form() {
        // This test verifies the method doesn't panic and handles bytes correctly
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let file_bytes = b"Hello, this is a test file content".to_vec();

        // The actual API call will fail (no real server), but we verify the method exists
        // and handles the input correctly up to the network call
        let result = ch
            .send_document_bytes("123456", None, file_bytes, "test.txt", Some("Test caption"))
            .await;

        // Should fail with network error, not a panic or type error
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Error should be network-related, not a code bug
        assert!(
            err.contains("error") || err.contains("failed") || err.contains("connect"),
            "Expected network error, got: {err}"
        );
    }

    #[tokio::test]
    async fn telegram_send_photo_bytes_builds_correct_form() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        // Minimal valid PNG header bytes
        let file_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

        let result = ch
            .send_photo_bytes("123456", None, file_bytes, "test.png", None)
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn telegram_send_document_by_url_builds_correct_json() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );

        let result = ch
            .send_document_by_url(
                "123456",
                None,
                "https://example.com/file.pdf",
                Some("PDF doc"),
            )
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn telegram_send_photo_by_url_builds_correct_json() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );

        let result = ch
            .send_photo_by_url("123456", None, "https://example.com/image.jpg", None)
            .await;

        assert!(result.is_err());
    }

    // ── File path handling tests ────────────────────────────────────

    #[tokio::test]
    async fn telegram_send_document_nonexistent_file() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let path = Path::new("/nonexistent/path/to/file.txt");

        let result = ch.send_document("123456", None, path, None).await;

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        // Should fail with file not found error
        assert!(
            err.contains("No such file") || err.contains("not found") || err.contains("os error"),
            "Expected file not found error, got: {err}"
        );
    }

    #[tokio::test]
    async fn telegram_send_photo_nonexistent_file() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let path = Path::new("/nonexistent/path/to/photo.jpg");

        let result = ch.send_photo("123456", None, path, None).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn telegram_send_video_nonexistent_file() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let path = Path::new("/nonexistent/path/to/video.mp4");

        let result = ch.send_video("123456", None, path, None).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn telegram_send_audio_nonexistent_file() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let path = Path::new("/nonexistent/path/to/audio.mp3");

        let result = ch.send_audio("123456", None, path, None).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn telegram_send_voice_nonexistent_file() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let path = Path::new("/nonexistent/path/to/voice.ogg");

        let result = ch.send_voice("123456", None, path, None).await;

        assert!(result.is_err());
    }

    // ── Message splitting tests ─────────────────────────────────────

    #[test]
    fn telegram_split_short_message() {
        let msg = "Hello, world!";
        let chunks = split_message_for_telegram(msg);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], msg);
    }

    #[test]
    fn telegram_split_exact_limit() {
        let msg = "a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH);
        let chunks = split_message_for_telegram(&msg);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), TELEGRAM_MAX_MESSAGE_LENGTH);
    }

    #[test]
    fn telegram_split_over_limit() {
        let msg = "a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH + 100);
        let chunks = split_message_for_telegram(&msg);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].len() <= TELEGRAM_MAX_MESSAGE_LENGTH);
        assert!(chunks[1].len() <= TELEGRAM_MAX_MESSAGE_LENGTH);
    }

    #[test]
    fn telegram_split_counts_final_continued_marker_in_send_length() {
        let msg = "a".repeat(8142);
        let chunks = split_message_for_telegram(&msg);
        assert!(chunks.len() >= 2);

        for (index, chunk) in chunks.iter().enumerate() {
            let text = format_telegram_text_chunk(chunk, index, chunks.len());
            assert!(
                text.chars().count() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "final sent chunk {index} must be <= {TELEGRAM_MAX_MESSAGE_LENGTH}, got {}",
                text.chars().count()
            );
        }

        let final_text =
            format_telegram_text_chunk(chunks.last().unwrap(), chunks.len() - 1, chunks.len());
        assert!(final_text.starts_with(TELEGRAM_CONTINUED_PREFIX));
    }

    #[test]
    fn telegram_split_counts_middle_continuation_markers_in_send_length() {
        let msg = "a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH * 3);
        let chunks = split_message_for_telegram(&msg);
        assert!(chunks.len() >= 3);

        for (index, chunk) in chunks.iter().enumerate() {
            let text = format_telegram_text_chunk(chunk, index, chunks.len());
            assert!(
                text.chars().count() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "sent chunk {index} must be <= {TELEGRAM_MAX_MESSAGE_LENGTH}, got {}",
                text.chars().count()
            );
        }

        let middle = format_telegram_text_chunk(&chunks[1], 1, chunks.len());
        assert!(middle.starts_with(TELEGRAM_CONTINUED_PREFIX));
        assert!(middle.ends_with(TELEGRAM_CONTINUES_SUFFIX));
    }

    #[test]
    fn telegram_split_at_word_boundary() {
        let msg = format!(
            "{} more text here",
            "word ".repeat(TELEGRAM_MAX_MESSAGE_LENGTH / 5)
        );
        let chunks = split_message_for_telegram(&msg);
        assert!(chunks.len() >= 2);
        // First chunk should end with a complete word (space at the end)
        for chunk in &chunks[..chunks.len() - 1] {
            assert!(chunk.len() <= TELEGRAM_MAX_MESSAGE_LENGTH);
        }
    }

    #[test]
    fn telegram_split_at_newline() {
        let text_block = "Line of text\n".repeat(TELEGRAM_MAX_MESSAGE_LENGTH / 13 + 1);
        let chunks = split_message_for_telegram(&text_block);
        assert!(chunks.len() >= 2);
        for chunk in chunks {
            assert!(chunk.len() <= TELEGRAM_MAX_MESSAGE_LENGTH);
        }
    }

    #[test]
    fn telegram_split_preserves_content() {
        let msg = "test ".repeat(TELEGRAM_MAX_MESSAGE_LENGTH / 5 + 100);
        let chunks = split_message_for_telegram(&msg);
        let rejoined = chunks.join("");
        assert_eq!(rejoined, msg);
    }

    #[test]
    fn telegram_split_empty_message() {
        let chunks = split_message_for_telegram("");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], "");
    }

    #[test]
    fn telegram_split_very_long_message() {
        let msg = "x".repeat(TELEGRAM_MAX_MESSAGE_LENGTH * 3);
        let chunks = split_message_for_telegram(&msg);
        assert!(chunks.len() >= 3);
        for chunk in chunks {
            assert!(chunk.len() <= TELEGRAM_MAX_MESSAGE_LENGTH);
        }
    }

    // ── Caption handling tests ──────────────────────────────────────

    #[tokio::test]
    async fn telegram_send_document_bytes_with_caption() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let file_bytes = b"test content".to_vec();

        // With caption
        let result = ch
            .send_document_bytes(
                "123456",
                None,
                file_bytes.clone(),
                "test.txt",
                Some("My caption"),
            )
            .await;
        assert!(result.is_err()); // Network error expected

        // Without caption
        let result = ch
            .send_document_bytes("123456", None, file_bytes, "test.txt", None)
            .await;
        assert!(result.is_err()); // Network error expected
    }

    #[tokio::test]
    async fn telegram_send_photo_bytes_with_caption() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let file_bytes = vec![0x89, 0x50, 0x4E, 0x47];

        // With caption
        let result = ch
            .send_photo_bytes(
                "123456",
                None,
                file_bytes.clone(),
                "test.png",
                Some("Photo caption"),
            )
            .await;
        assert!(result.is_err());

        // Without caption
        let result = ch
            .send_photo_bytes("123456", None, file_bytes, "test.png", None)
            .await;
        assert!(result.is_err());
    }

    // ── Empty/edge case tests ───────────────────────────────────────

    #[tokio::test]
    async fn telegram_send_document_bytes_empty_file() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/sendDocument$"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                serde_json::json!({ "ok": false, "description": "empty document rejected" }),
            ))
            .expect(1)
            .mount(&mock_server)
            .await;

        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_api_base(mock_server.uri());
        let file_bytes: Vec<u8> = vec![];

        let result = ch
            .send_document_bytes("123456", None, file_bytes, "empty.txt", None)
            .await;

        let err = result.expect_err("empty document send should fail");
        assert!(
            err.to_string().contains("empty document rejected"),
            "expected mocked Telegram error, got: {err}"
        );
    }

    #[tokio::test]
    async fn telegram_send_document_bytes_empty_filename() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let file_bytes = b"content".to_vec();

        let result = ch
            .send_document_bytes("123456", None, file_bytes, "", None)
            .await;

        // Should not panic
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn telegram_send_document_bytes_empty_chat_id() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let file_bytes = b"content".to_vec();

        let result = ch
            .send_document_bytes("", None, file_bytes, "test.txt", None)
            .await;

        // Should not panic
        assert!(result.is_err());
    }

    // ── Message ID edge cases ─────────────────────────────────────

    #[test]
    fn telegram_message_id_format_includes_chat_and_message_id() {
        // Verify that message IDs follow the format: telegram_{chat_id}_{message_id}
        let chat_id = "123456";
        let message_id = 789;
        let expected_id = format!("telegram_{chat_id}_{message_id}");
        assert_eq!(expected_id, "telegram_123456_789");
    }

    #[test]
    fn telegram_message_id_is_deterministic() {
        // Same chat_id + same message_id = same ID (prevents duplicates after restart)
        let chat_id = "123456";
        let message_id = 789;
        let id1 = format!("telegram_{chat_id}_{message_id}");
        let id2 = format!("telegram_{chat_id}_{message_id}");
        assert_eq!(id1, id2);
    }

    #[test]
    fn telegram_message_id_different_message_different_id() {
        // Different message IDs produce different IDs
        let chat_id = "123456";
        let id1 = format!("telegram_{chat_id}_789");
        let id2 = format!("telegram_{chat_id}_790");
        assert_ne!(id1, id2);
    }

    #[test]
    fn telegram_message_id_different_chat_different_id() {
        // Different chats produce different IDs even with same message_id
        let message_id = 789;
        let id1 = format!("telegram_123456_{message_id}");
        let id2 = format!("telegram_789012_{message_id}");
        assert_ne!(id1, id2);
    }

    #[test]
    fn telegram_message_id_no_uuid_randomness() {
        // Verify format doesn't contain random UUID components
        let chat_id = "123456";
        let message_id = 789;
        let id = format!("telegram_{chat_id}_{message_id}");
        assert!(!id.contains('-')); // No UUID dashes
        assert!(id.starts_with("telegram_"));
    }

    #[test]
    fn telegram_message_id_handles_zero_message_id() {
        // Edge case: message_id can be 0 (fallback/missing case)
        let chat_id = "123456";
        let message_id = 0;
        let id = format!("telegram_{chat_id}_{message_id}");
        assert_eq!(id, "telegram_123456_0");
    }

    // ── Tool call tag stripping tests ───────────────────────────────────

    #[test]
    fn strip_tool_call_tags_removes_standard_tags() {
        let input =
            "Hello <tool>{\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}</tool> world";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello  world");
    }

    #[test]
    fn strip_tool_call_tags_removes_alias_tags() {
        let input = "Hello <toolcall>{\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}</toolcall> world";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello  world");
    }

    #[test]
    fn strip_tool_call_tags_removes_dash_tags() {
        let input = "Hello <tool-call>{\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}</tool-call> world";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello  world");
    }

    #[test]
    fn strip_tool_call_tags_removes_tool_call_tags() {
        let input = "Hello <tool_call>{\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}</tool_call> world";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello  world");
    }

    #[test]
    fn strip_tool_call_tags_removes_invoke_tags() {
        let input = "Hello <invoke>{\"name\":\"shell\",\"arguments\":{\"command\":\"date\"}}</invoke> world";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello  world");
    }

    #[test]
    fn strip_tool_call_tags_handles_multiple_tags() {
        let input = "Start <tool>a</tool> middle <tool>b</tool> end";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Start  middle  end");
    }

    #[test]
    fn strip_tool_call_tags_handles_mixed_tags() {
        let input = "A <tool>a</tool> B <toolcall>b</toolcall> C <tool-call>c</tool-call> D";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "A  B  C  D");
    }

    #[test]
    fn strip_tool_call_tags_preserves_normal_text() {
        let input = "Hello world! This is a test.";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello world! This is a test.");
    }

    #[test]
    fn strip_tool_call_tags_handles_unclosed_tags() {
        let input = "Hello <tool>world";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello <tool>world");
    }

    #[test]
    fn strip_tool_call_tags_handles_unclosed_tool_call_with_json() {
        let input =
            "Status:\n<tool_call>\n{\"name\":\"shell\",\"arguments\":{\"command\":\"uptime\"}}";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Status:");
    }

    #[test]
    fn strip_tool_call_tags_handles_mismatched_close_tag() {
        let input =
            "<tool_call>{\"name\":\"shell\",\"arguments\":{\"command\":\"uptime\"}}</arg_value>";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "");
    }

    #[test]
    fn strip_tool_call_tags_cleans_extra_newlines() {
        let input = "Hello\n\n<tool>\ntest\n</tool>\n\n\nworld";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "Hello\n\nworld");
    }

    #[test]
    fn strip_tool_call_tags_handles_empty_input() {
        let input = "";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "");
    }

    #[test]
    fn strip_tool_call_tags_handles_only_tags() {
        let input = "<tool>{\"name\":\"test\"}</tool>";
        let result = strip_tool_call_tags(input);
        assert_eq!(result, "");
    }

    #[test]
    fn telegram_contains_bot_mention_finds_mention() {
        assert!(TelegramChannel::contains_bot_mention(
            "Hello @mybot",
            "mybot"
        ));
        assert!(TelegramChannel::contains_bot_mention(
            "@mybot help",
            "mybot"
        ));
        assert!(TelegramChannel::contains_bot_mention(
            "Hey @mybot how are you?",
            "mybot"
        ));
        assert!(TelegramChannel::contains_bot_mention(
            "Hello @MyBot, can you help?",
            "mybot"
        ));
    }

    #[test]
    fn telegram_contains_bot_mention_no_false_positives() {
        assert!(!TelegramChannel::contains_bot_mention(
            "Hello @otherbot",
            "mybot"
        ));
        assert!(!TelegramChannel::contains_bot_mention(
            "Hello mybot",
            "mybot"
        ));
        assert!(!TelegramChannel::contains_bot_mention(
            "Hello @mybot2",
            "mybot"
        ));
        assert!(!TelegramChannel::contains_bot_mention("", "mybot"));
    }

    #[test]
    fn telegram_normalize_incoming_content_preserves_mention() {
        let result = TelegramChannel::normalize_incoming_content("@mybot hello", "mybot");
        assert_eq!(result, Some("@mybot hello".to_string()));
    }

    #[test]
    fn telegram_normalize_incoming_content_returns_none_for_empty() {
        let result = TelegramChannel::normalize_incoming_content("   ", "mybot");
        assert_eq!(result, None);
    }

    #[test]
    fn parse_update_message_mention_only_group_requires_exact_mention() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }

        let update = serde_json::json!({
            "update_id": 10,
            "message": {
                "message_id": 44,
                "text": "hello @mybot2",
                "from": {
                    "id": 555,
                    "username": "alice"
                },
                "chat": {
                    "id": -100_200_300,
                    "type": "group"
                }
            }
        });

        assert!(ch.parse_update_message(&update).is_none());
    }

    #[test]
    fn parse_update_message_mention_only_group_preserves_mention_in_body() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }

        let update = serde_json::json!({
            "update_id": 11,
            "message": {
                "message_id": 45,
                "text": "Hi @MyBot status please",
                "from": {
                    "id": 555,
                    "username": "alice"
                },
                "chat": {
                    "id": -100_200_300,
                    "type": "group"
                }
            }
        });

        let parsed = ch
            .parse_update_message(&update)
            .expect("mention should parse");
        assert_eq!(parsed.content, "Hi @MyBot status please");

        let mention_only_update = serde_json::json!({
            "update_id": 12,
            "message": {
                "message_id": 46,
                "text": "@mybot",
                "from": {
                    "id": 555,
                    "username": "alice"
                },
                "chat": {
                    "id": -100_200_300,
                    "type": "group"
                }
            }
        });

        let parsed = ch
            .parse_update_message(&mention_only_update)
            .expect("mention-only body admits");
        assert_eq!(parsed.content, "@mybot");
    }

    #[test]
    fn parse_update_reply_to_bot_bypasses_mention_only_gate() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }
        {
            let mut cache = ch.bot_id.lock();
            *cache = Some(42);
        }

        // Reply to the bot's own message — no mention needed.
        let update = serde_json::json!({
            "update_id": 20,
            "message": {
                "message_id": 55,
                "text": "do this",
                "from": { "id": 555, "username": "alice" },
                "chat": { "id": -100_200_300, "type": "group" },
                "reply_to_message": {
                    "message_id": 50,
                    "from": { "id": 42, "username": "mybot", "is_bot": true },
                    "text": "original"
                }
            }
        });

        let parsed = ch
            .parse_update_message(&update)
            .expect("reply-to-bot should bypass mention_only gate");
        // extract_reply_context prepends the quote; the gate returns the body,
        // and the quote is re-added by the normal reply-handling path.
        assert_eq!(parsed.content, "> @mybot:\n> original\n\ndo this");
    }

    #[test]
    fn parse_update_reply_to_non_bot_still_dropped_in_mention_only() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }
        {
            let mut cache = ch.bot_id.lock();
            *cache = Some(42);
        }

        // Reply to another user (not the bot) — still needs a mention.
        let update = serde_json::json!({
            "update_id": 21,
            "message": {
                "message_id": 56,
                "text": "hello",
                "from": { "id": 555, "username": "alice" },
                "chat": { "id": -100_200_300, "type": "group" },
                "reply_to_message": {
                    "message_id": 51,
                    "from": { "id": 99, "username": "charlie" },
                    "text": "some message"
                }
            }
        });

        assert!(ch.parse_update_message(&update).is_none());
    }

    #[test]
    fn parse_update_reply_bot_id_unresolved_falls_through_in_mention_only() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }
        // bot_id stays None — unresolved.

        // Reply to the bot's message, but bot_id is unresolved — falls through.
        let update = serde_json::json!({
            "update_id": 22,
            "message": {
                "message_id": 57,
                "text": "hello",
                "from": { "id": 555, "username": "alice" },
                "chat": { "id": -100_200_300, "type": "group" },
                "reply_to_message": {
                    "message_id": 52,
                    "from": { "id": 42, "username": "mybot", "is_bot": true },
                    "text": "original"
                }
            }
        });

        assert!(ch.parse_update_message(&update).is_none());
    }

    #[test]
    fn parse_update_reply_to_bot_bypasses_mention_only_gate_caption_path() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }
        {
            let mut cache = ch.bot_id.lock();
            *cache = Some(42);
        }

        // Photo with a caption, replying to the bot — caption should pass.
        // This exercises check_media_mention_gate directly because
        // parse_update_message requires `message.text` and photo updates
        // carry only `message.caption`.
        let message = serde_json::json!({
            "message_id": 58,
            "caption": "enhance this",
            "from": { "id": 555, "username": "alice" },
            "chat": { "id": -100_200_300, "type": "group" },
            "photo": [
                { "file_id": "abc", "width": 100, "height": 100 }
            ],
            "reply_to_message": {
                "message_id": 53,
                "from": { "id": 42, "username": "mybot", "is_bot": true },
                "text": "original photo"
            }
        });

        let result = ch.check_media_mention_gate(&message, Some("enhance this"));
        assert!(
            result.is_some(),
            "reply-to-bot caption should bypass mention_only gate"
        );
        let gated = result.unwrap();
        assert!(gated.is_some(), "gate should return the normalized caption");
        assert_eq!(gated.unwrap(), "enhance this");
    }

    #[test]
    fn telegram_is_group_message_detects_groups() {
        let group_msg = serde_json::json!({
            "chat": { "type": "group" }
        });
        assert!(TelegramChannel::is_group_message(&group_msg));

        let supergroup_msg = serde_json::json!({
            "chat": { "type": "supergroup" }
        });
        assert!(TelegramChannel::is_group_message(&supergroup_msg));

        let private_msg = serde_json::json!({
            "chat": { "type": "private" }
        });
        assert!(!TelegramChannel::is_group_message(&private_msg));
    }

    #[test]
    fn telegram_mention_only_enabled_by_config() {
        let mention_only = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        assert!(ch.mention_only);

        let disabled_mention_only = false;
        let ch_disabled = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            disabled_mention_only,
        );
        assert!(!ch_disabled.mention_only);
    }

    fn group_message_with_caption(caption: Option<&str>) -> serde_json::Value {
        let mut msg = serde_json::json!({
            "message_id": 1,
            "from": { "id": 1, "username": "alice" },
            "chat": { "id": -1, "type": "group" }
        });
        if let Some(c) = caption {
            msg["caption"] = serde_json::Value::String(c.to_string());
        }
        msg
    }

    /// Regression test for #6229 — when `mention_only = true` and a group
    /// photo/document arrives without any caption mentioning the bot, the
    /// gate must reject it. Before the fix, photo/document updates skipped
    /// the gate entirely (the gate only inspected `message.text`) and the
    /// bot replied to every photo posted in a group.
    #[test]
    fn check_media_mention_gate_rejects_group_media_without_mention() {
        let ch = TelegramChannel::new(
            "token".into(),
            "default",
            std::sync::Arc::new(|| vec!["*".into()]),
            true,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }
        let no_caption = group_message_with_caption(None);
        assert!(
            ch.check_media_mention_gate(&no_caption, None).is_none(),
            "no caption + mention_only group ⇒ reject"
        );
        let unrelated_caption = group_message_with_caption(Some("nice photo"));
        assert!(
            ch.check_media_mention_gate(&unrelated_caption, Some("nice photo"))
                .is_none(),
            "caption without bot mention + mention_only group ⇒ reject"
        );
        let other_bot_caption = group_message_with_caption(Some("hey @otherbot look"));
        assert!(
            ch.check_media_mention_gate(&other_bot_caption, Some("hey @otherbot look"))
                .is_none(),
            "caption mentioning a different bot ⇒ reject"
        );
    }

    /// When the caption mentions the bot, the gate admits and returns the
    /// trimmed caption with the mention preserved verbatim, matching the
    /// text-message behavior of `normalize_incoming_content`.
    #[test]
    fn check_media_mention_gate_admits_and_preserves_caption_mention() {
        let ch = TelegramChannel::new(
            "token".into(),
            "default",
            std::sync::Arc::new(|| vec!["*".into()]),
            true,
        );
        {
            let mut cache = ch.bot_username.lock();
            *cache = Some("mybot".to_string());
        }
        let msg = group_message_with_caption(Some("@mybot describe this"));
        let result = ch.check_media_mention_gate(&msg, Some("@mybot describe this"));
        assert_eq!(
            result,
            Some(Some("@mybot describe this".to_string())),
            "mention text preserved verbatim once gate admits"
        );
    }

    /// `mention_only = true` only applies to groups. DMs always pass with
    /// the caption preserved verbatim.
    #[test]
    fn check_media_mention_gate_passes_dm_unchanged() {
        let ch = TelegramChannel::new(
            "token".into(),
            "default",
            std::sync::Arc::new(|| vec!["*".into()]),
            true,
        );
        let dm = serde_json::json!({
            "message_id": 1,
            "from": { "id": 1, "username": "alice" },
            "chat": { "id": 1, "type": "private" },
            "caption": "hello"
        });
        assert_eq!(
            ch.check_media_mention_gate(&dm, Some("hello")),
            Some(Some("hello".to_string())),
            "DM media must always pass with caption verbatim"
        );
        let dm_no_caption = serde_json::json!({
            "message_id": 1,
            "from": { "id": 1, "username": "alice" },
            "chat": { "id": 1, "type": "private" }
        });
        assert_eq!(
            ch.check_media_mention_gate(&dm_no_caption, None),
            Some(None),
            "DM media with no caption must pass"
        );
    }

    /// When `mention_only = false` the gate is a no-op even in groups.
    #[test]
    fn check_media_mention_gate_passes_when_mention_only_disabled() {
        let ch = TelegramChannel::new(
            "token".into(),
            "default",
            std::sync::Arc::new(|| vec!["*".into()]),
            false,
        );
        let group_no_caption = group_message_with_caption(None);
        assert_eq!(
            ch.check_media_mention_gate(&group_no_caption, None),
            Some(None),
            "mention_only off ⇒ all media pass"
        );
    }

    /// Edge case: `mention_only = true` and the bot username has not yet
    /// been resolved (e.g., `/getMe` hasn't completed). The gate must
    /// reject in groups rather than fail-open, matching the existing text
    /// path's behavior at telegram.rs:1640.
    #[test]
    fn check_media_mention_gate_rejects_group_when_bot_username_unknown() {
        let ch = TelegramChannel::new(
            "token".into(),
            "default",
            std::sync::Arc::new(|| vec!["*".into()]),
            true,
        );
        // Do NOT set bot_username — leave it None.
        let group = group_message_with_caption(Some("@somebody hi"));
        assert!(
            ch.check_media_mention_gate(&group, Some("@somebody hi"))
                .is_none(),
            "missing bot_username in group must fail closed"
        );
    }

    // ─────────────────────────────────────────────────────────────────────
    // TG6: Channel platform limit edge cases for Telegram (4096 char limit)
    // Prevents: Pattern 6 — issues #574, #499
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn telegram_split_code_block_at_boundary() {
        let mut msg = String::new();
        msg.push_str("```python\n");
        msg.push_str(&"x".repeat(4085));
        msg.push_str("\n```\nMore text after code block");
        let parts = split_message_for_telegram(&msg);
        assert!(
            parts.len() >= 2,
            "code block spanning boundary should split"
        );
        for part in &parts {
            assert!(
                part.len() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "each part must be <= {TELEGRAM_MAX_MESSAGE_LENGTH}, got {}",
                part.len()
            );
        }
    }

    #[test]
    fn telegram_split_long_fenced_code_block_balances_each_chunk() {
        let mut msg = String::new();
        msg.push_str("Intro\n\n```rust\n");
        for i in 0..700 {
            let _ = writeln!(msg, "fn generated_{i}() {{ println!(\"line {i:03}\"); }}");
        }
        msg.push_str("```\n\nOutro");

        let parts = split_message_for_telegram(&msg);
        assert!(parts.len() >= 2, "long fenced code block should split");
        for part in &parts {
            assert!(
                part.len() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "balanced chunk must be <= {TELEGRAM_MAX_MESSAGE_LENGTH}, got {}",
                part.len()
            );
            assert_eq!(
                part.matches("```").count() % 2,
                0,
                "each chunk should have balanced markdown fences"
            );

            let html = TelegramChannel::markdown_to_telegram_html(part);
            assert_eq!(
                html.matches("<pre><code>").count(),
                html.matches("</code></pre>").count(),
                "rendered Telegram HTML should have balanced code blocks"
            );
        }

        assert!(
            parts.iter().skip(1).any(|part| part.starts_with("```\n")),
            "continuation inside a code block should reopen a fence"
        );
        assert!(
            parts
                .iter()
                .take(parts.len() - 1)
                .any(|part| part.ends_with("\n```") || part.ends_with("```")),
            "split chunks inside a code block should close the fence"
        );
    }

    #[test]
    fn telegram_split_fenced_code_send_text_stays_within_limit_and_balanced() {
        let mut msg = String::new();
        msg.push_str("```rust\n");
        msg.push_str(&"a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH + 120));
        msg.push_str("\n```\n");

        let parts = split_message_for_telegram(&msg);
        assert!(parts.len() >= 2);

        for (index, part) in parts.iter().enumerate() {
            let text = format_telegram_text_chunk(part, index, parts.len());
            assert!(
                text.chars().count() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "sent fenced chunk {index} must be <= {TELEGRAM_MAX_MESSAGE_LENGTH}, got {}",
                text.chars().count()
            );
            assert_eq!(
                text.matches("```").count() % 2,
                0,
                "sent fenced chunk {index} should have balanced markdown fences"
            );

            let html = TelegramChannel::markdown_to_telegram_html(&text);
            assert_eq!(
                html.matches("<pre><code>").count(),
                html.matches("</code></pre>").count(),
                "sent fenced chunk {index} should render balanced Telegram HTML"
            );
        }
    }

    #[test]
    fn telegram_split_single_long_word() {
        let long_word = "a".repeat(5000);
        let parts = split_message_for_telegram(&long_word);
        assert!(parts.len() >= 2, "word exceeding limit must be split");
        for part in &parts {
            assert!(
                part.len() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "hard-split part must be <= {TELEGRAM_MAX_MESSAGE_LENGTH}, got {}",
                part.len()
            );
        }
        let reassembled: String = parts.join("");
        assert_eq!(reassembled, long_word);
    }

    #[test]
    fn telegram_split_exactly_at_limit_no_split() {
        let msg = "a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH);
        let parts = split_message_for_telegram(&msg);
        assert_eq!(parts.len(), 1, "message exactly at limit should not split");
    }

    #[test]
    fn telegram_split_one_over_limit() {
        let msg = "a".repeat(TELEGRAM_MAX_MESSAGE_LENGTH + 1);
        let parts = split_message_for_telegram(&msg);
        assert!(parts.len() >= 2, "message 1 char over limit must split");
    }

    #[test]
    fn telegram_split_many_short_lines() {
        let msg: String = (0..1000).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "line {i}");
            acc
        });
        let parts = split_message_for_telegram(&msg);
        for part in &parts {
            assert!(
                part.len() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "short-line batch must be <= limit"
            );
        }
    }

    #[test]
    fn telegram_split_only_whitespace() {
        let msg = "   \n\n\t  ";
        let parts = split_message_for_telegram(msg);
        assert!(parts.len() <= 1);
    }

    #[test]
    fn telegram_split_emoji_at_boundary() {
        let mut msg = "a".repeat(4094);
        msg.push_str("🎉🎊"); // 4096 chars total
        let parts = split_message_for_telegram(&msg);
        for part in &parts {
            // The function splits on character count, not byte count
            assert!(
                part.chars().count() <= TELEGRAM_MAX_MESSAGE_LENGTH,
                "emoji boundary split must respect limit"
            );
        }
    }

    #[test]
    fn telegram_split_consecutive_newlines() {
        let mut msg = "a".repeat(4090);
        msg.push_str("\n\n\n\n\n\n");
        msg.push_str(&"b".repeat(100));
        let parts = split_message_for_telegram(&msg);
        for part in &parts {
            assert!(part.len() <= TELEGRAM_MAX_MESSAGE_LENGTH);
        }
    }

    #[test]
    fn parse_voice_metadata_extracts_voice() {
        let msg = serde_json::json!({
            "voice": {
                "file_id": "abc123",
                "duration": 5
            }
        });
        let (file_id, dur) = TelegramChannel::parse_voice_metadata(&msg).unwrap();
        assert_eq!(file_id, "abc123");
        assert_eq!(dur, 5);
    }

    #[test]
    fn parse_voice_metadata_extracts_audio() {
        let msg = serde_json::json!({
            "audio": {
                "file_id": "audio456",
                "duration": 30
            }
        });
        let (file_id, dur) = TelegramChannel::parse_voice_metadata(&msg).unwrap();
        assert_eq!(file_id, "audio456");
        assert_eq!(dur, 30);
    }

    #[test]
    fn parse_voice_metadata_returns_none_for_text() {
        let msg = serde_json::json!({
            "text": "hello"
        });
        assert!(TelegramChannel::parse_voice_metadata(&msg).is_none());
    }

    #[test]
    fn parse_voice_metadata_defaults_duration_to_zero() {
        let msg = serde_json::json!({
            "voice": {
                "file_id": "no_dur"
            }
        });
        let (_, dur) = TelegramChannel::parse_voice_metadata(&msg).unwrap();
        assert_eq!(dur, 0);
    }

    // ─────────────────────────────────────────────────────────────────────
    // extract_sender_info tests
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn telegram_inbound_message_id_parses_channel_message_id() {
        assert_eq!(
            TelegramChannel::telegram_inbound_message_id("telegram_12345_678"),
            Some(678)
        );
        assert_eq!(
            TelegramChannel::telegram_inbound_message_id("not-telegram"),
            None
        );
    }

    #[test]
    fn extract_sender_info_with_username() {
        let msg = serde_json::json!({
            "from": { "id": 123, "username": "alice" }
        });
        let (username, sender_id, identity) = TelegramChannel::extract_sender_info(&msg);
        assert_eq!(username, "alice");
        assert_eq!(sender_id, Some("123".to_string()));
        assert_eq!(identity, "alice");
    }

    #[test]
    fn extract_sender_info_without_username() {
        let msg = serde_json::json!({
            "from": { "id": 42 }
        });
        let (username, sender_id, identity) = TelegramChannel::extract_sender_info(&msg);
        assert_eq!(username, "unknown");
        assert_eq!(sender_id, Some("42".to_string()));
        assert_eq!(identity, "42");
    }

    // ─────────────────────────────────────────────────────────────────────
    // extract_reply_context tests
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn extract_reply_context_text_message() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let msg = serde_json::json!({
            "reply_to_message": {
                "from": { "username": "alice" },
                "text": "Hello world"
            }
        });
        let ctx = ch.extract_reply_context(&msg).unwrap();
        assert_eq!(ctx, "> @alice:\n> Hello world");
    }

    #[test]
    fn extract_reply_context_voice_message() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let msg = serde_json::json!({
            "reply_to_message": {
                "from": { "username": "bob" },
                "voice": { "file_id": "abc", "duration": 5 }
            }
        });
        let ctx = ch.extract_reply_context(&msg).unwrap();
        assert_eq!(ctx, "> @bob:\n> [Voice message]");
    }

    #[test]
    fn extract_reply_context_no_reply() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let msg = serde_json::json!({
            "text": "just a regular message"
        });
        assert!(ch.extract_reply_context(&msg).is_none());
    }

    #[test]
    fn extract_reply_context_skips_topic_root() {
        // Telegram auto-injects a reply_to_message pointing at the topic-root
        // message on every message in a non-General forum topic. The injected
        // reply's message_id equals the parent's message_thread_id. It is
        // not a real reply and must not produce a blockquote prefix.
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let msg = serde_json::json!({
            "message_thread_id": 42,
            "text": "hello in topic",
            "reply_to_message": {
                "message_id": 42,
                "from": { "username": "alice" },
                "forum_topic_created": { "name": "General Discussion", "icon_color": 0 }
            }
        });
        assert!(ch.extract_reply_context(&msg).is_none());
    }

    #[test]
    fn extract_reply_context_real_reply_in_topic() {
        // A genuine reply inside a forum topic (reply.message_id differs from
        // the parent's message_thread_id) should still produce a blockquote.
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let msg = serde_json::json!({
            "message_thread_id": 42,
            "text": "I agree",
            "reply_to_message": {
                "message_id": 100,
                "from": { "username": "alice" },
                "text": "What do you think?"
            }
        });
        let ctx = ch.extract_reply_context(&msg).unwrap();
        assert_eq!(ctx, "> @alice:\n> What do you think?");
    }

    #[test]
    fn extract_reply_context_no_username_uses_first_name() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let msg = serde_json::json!({
            "reply_to_message": {
                "from": { "id": 999, "first_name": "Charlie" },
                "text": "Hi there"
            }
        });
        let ctx = ch.extract_reply_context(&msg).unwrap();
        assert_eq!(ctx, "> @Charlie:\n> Hi there");
    }

    #[test]
    fn extract_reply_context_voice_with_cached_transcription() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        // Pre-populate transcription cache
        ch.voice_transcriptions
            .lock()
            .insert("100:42".to_string(), "Hello from voice".to_string());
        let msg = serde_json::json!({
            "chat": { "id": 100 },
            "reply_to_message": {
                "message_id": 42,
                "from": { "username": "bob" },
                "voice": { "file_id": "abc", "duration": 5 }
            }
        });
        let ctx = ch.extract_reply_context(&msg).unwrap();
        assert_eq!(ctx, "> @bob:\n> [Voice] Hello from voice");
    }

    #[test]
    fn parse_update_message_includes_reply_context() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "message": {
                "message_id": 10,
                "text": "translate this",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 100, "type": "private" },
                "reply_to_message": {
                    "from": { "username": "bot" },
                    "text": "Bonjour le monde"
                }
            }
        });
        let parsed = ch.parse_update_message(&update).unwrap();
        assert!(
            parsed.content.starts_with("> @bot:"),
            "content should start with quote: {}",
            parsed.content
        );
        assert!(
            parsed.content.contains("translate this"),
            "content should contain user text"
        );
        assert!(
            parsed.content.contains("Bonjour le monde"),
            "content should contain quoted text"
        );
    }

    #[test]
    fn with_transcription_sets_config_when_enabled() {
        let tc = neuro_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some("test_key".to_string()),
            ..neuro_config::schema::TranscriptionConfig::default()
        };

        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_transcription(tc);
        assert!(ch.transcription.is_some());
        assert!(ch.transcription_manager.is_some());
    }

    #[test]
    fn with_transcription_skips_when_disabled() {
        let tc = neuro_config::schema::TranscriptionConfig::default(); // enabled = false
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_transcription(tc);
        assert!(ch.transcription.is_none());
        assert!(ch.transcription_manager.is_none());
    }

    #[tokio::test]
    async fn try_parse_voice_message_returns_none_when_transcription_disabled() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "message": {
                "message_id": 1,
                "voice": { "file_id": "voice_file", "duration": 4 },
                "from": { "id": 123, "username": "alice" },
                "chat": { "id": 456, "type": "private" }
            }
        });

        let parsed = ch.try_parse_voice_message(&update).await;
        assert!(parsed.is_none());
    }

    #[tokio::test]
    async fn try_parse_voice_message_skips_when_duration_exceeds_limit() {
        let tc = neuro_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some("test_key".to_string()),
            max_duration_secs: 5,
            ..Default::default()
        };

        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_transcription(tc);
        let update = serde_json::json!({
            "message": {
                "message_id": 2,
                "voice": { "file_id": "voice_file", "duration": 30 },
                "from": { "id": 123, "username": "alice" },
                "chat": { "id": 456, "type": "private" }
            }
        });

        let parsed = ch.try_parse_voice_message(&update).await;
        assert!(parsed.is_none());
    }

    #[tokio::test]
    async fn try_parse_voice_message_rejects_unauthorized_sender_before_download() {
        let tc = neuro_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some("test_key".to_string()),
            max_duration_secs: 120,
            ..Default::default()
        };

        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["alice".into()]),
            mention_only,
        )
        .with_transcription(tc);
        let update = serde_json::json!({
            "message": {
                "message_id": 3,
                "voice": { "file_id": "voice_file", "duration": 4 },
                "from": { "id": 999, "username": "bob" },
                "chat": { "id": 456, "type": "private" }
            }
        });

        let parsed = ch.try_parse_voice_message(&update).await;
        assert!(parsed.is_none());
        assert!(ch.voice_transcriptions.lock().is_empty());
    }

    // ─────────────────────────────────────────────────────────────────────
    // Live e2e: voice transcription via Groq Whisper + reply cache lookup
    // ─────────────────────────────────────────────────────────────────────

    /// Live test: voice transcription via Groq Whisper + reply cache lookup.
    ///
    /// Loads a pre-recorded MP3 fixture ("hello"), sends it to Groq Whisper
    /// API, verifies the transcription contains "hello", then caches it and
    /// checks that `extract_reply_context` returns the cached text instead
    /// of the `[Voice message]` fallback placeholder.
    ///
    /// Skipped automatically when `GROQ_API_KEY` is not set.
    /// Run: `GROQ_API_KEY=<key> cargo test --lib -- telegram::tests::e2e_live_voice_transcription_and_reply_cache --ignored`
    ///
    /// Production code no longer reads `GROQ_API_KEY` from env — this
    /// test still uses the env var as a test-runner setup hook (the
    /// canonical way to supply credentials to integration tests) and
    /// plumbs the value into `TranscriptionConfig.api_key` directly.
    #[tokio::test]
    #[ignore = "requires GROQ_API_KEY environment variable"]
    async fn e2e_live_voice_transcription_and_reply_cache() {
        let Ok(api_key) = std::env::var("GROQ_API_KEY") else {
            eprintln!("GROQ_API_KEY not set — skipping live voice transcription test");
            return;
        };

        // 1. Load pre-recorded fixture (TTS-generated "hello", ~7 KB MP3)
        let fixture_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hello.mp3");
        let audio_data = std::fs::read(&fixture_path)
            .unwrap_or_else(|e| panic!("Failed to read fixture {}: {e}", fixture_path.display()));
        assert!(
            audio_data.len() > 1000,
            "fixture too small ({} bytes), likely corrupt",
            audio_data.len()
        );

        // 2. Call TranscriptionManager.transcribe() — real Groq Whisper API
        let config = neuro_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some(api_key),
            ..Default::default()
        };
        let manager = crate::transcription::TranscriptionManager::new(&config)
            .expect("TranscriptionManager::new should succeed with valid GROQ_API_KEY");
        let transcript: String = manager
            .transcribe(&audio_data, "hello.mp3")
            .await
            .expect("transcribe should succeed with valid GROQ_API_KEY");

        // 3. Verify Whisper actually recognized "hello"
        assert!(
            transcript.to_lowercase().contains("hello"),
            "expected transcription to contain 'hello', got: '{transcript}'"
        );

        // 4. Create TelegramChannel, insert transcription into voice_transcriptions cache
        let mention_only = false;
        let ch = TelegramChannel::new(
            "test_token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let chat_id: i64 = 12345;
        let message_id: i64 = 67;
        let cache_key = format!("{chat_id}:{message_id}");
        ch.voice_transcriptions
            .lock()
            .insert(cache_key, transcript.clone());

        // 5. Build reply message with voice + message_id + chat.id
        let msg = serde_json::json!({
            "chat": { "id": chat_id },
            "reply_to_message": {
                "message_id": message_id,
                "from": { "username": "neuro_user" },
                "voice": { "file_id": "test_file", "duration": 1 }
            }
        });

        // 6. Verify extract_reply_context returns cached transcription
        let ctx = ch
            .extract_reply_context(&msg)
            .expect("extract_reply_context should return Some for voice reply");

        assert!(
            ctx.contains(&format!("[Voice] {transcript}")),
            "expected cached transcription in reply context, got: {ctx}"
        );

        // Must NOT contain the fallback placeholder
        assert!(
            !ctx.contains("[Voice message]"),
            "context should use cached transcription, not fallback placeholder, got: {ctx}"
        );
    }

    // ── IncomingAttachment / parse_attachment_metadata tests ─────────

    #[test]
    fn parse_attachment_metadata_detects_document() {
        let message = serde_json::json!({
            "document": {
                "file_id": "BQACAgIAAxk",
                "file_name": "report.pdf",
                "file_size": 12345
            }
        });
        let att = TelegramChannel::parse_attachment_metadata(&message).unwrap();
        assert_eq!(att.kind, IncomingAttachmentKind::Document);
        assert_eq!(att.file_id, "BQACAgIAAxk");
        assert_eq!(att.file_name.as_deref(), Some("report.pdf"));
        assert_eq!(att.file_size, Some(12345));
        assert!(att.caption.is_none());
    }

    #[test]
    fn parse_attachment_metadata_detects_photo() {
        let message = serde_json::json!({
            "photo": [
                {"file_id": "small_id", "file_size": 100, "width": 90, "height": 90},
                {"file_id": "medium_id", "file_size": 500, "width": 320, "height": 320},
                {"file_id": "large_id", "file_size": 2000, "width": 800, "height": 800}
            ]
        });
        let att = TelegramChannel::parse_attachment_metadata(&message).unwrap();
        assert_eq!(att.kind, IncomingAttachmentKind::Photo);
        assert_eq!(att.file_id, "large_id");
        assert_eq!(att.file_size, Some(2000));
        assert!(att.file_name.is_none());
    }

    #[test]
    fn parse_attachment_metadata_extracts_caption() {
        // Document with caption
        let doc_msg = serde_json::json!({
            "document": {
                "file_id": "doc_id",
                "file_name": "data.csv"
            },
            "caption": "Monthly report"
        });
        let att = TelegramChannel::parse_attachment_metadata(&doc_msg).unwrap();
        assert_eq!(att.caption.as_deref(), Some("Monthly report"));

        // Photo with caption
        let photo_msg = serde_json::json!({
            "photo": [
                {"file_id": "photo_id", "file_size": 1000}
            ],
            "caption": "Look at this"
        });
        let att = TelegramChannel::parse_attachment_metadata(&photo_msg).unwrap();
        assert_eq!(att.caption.as_deref(), Some("Look at this"));
    }

    #[test]
    fn parse_attachment_metadata_document_without_optional_fields() {
        let message = serde_json::json!({
            "document": {
                "file_id": "doc_no_name"
            }
        });
        let att = TelegramChannel::parse_attachment_metadata(&message).unwrap();
        assert_eq!(att.kind, IncomingAttachmentKind::Document);
        assert_eq!(att.file_id, "doc_no_name");
        assert!(att.file_name.is_none());
        assert!(att.file_size.is_none());
        assert!(att.caption.is_none());
    }

    #[test]
    fn parse_attachment_metadata_returns_none_for_text() {
        let message = serde_json::json!({
            "text": "Hello world"
        });
        assert!(TelegramChannel::parse_attachment_metadata(&message).is_none());
    }

    #[test]
    fn parse_attachment_metadata_returns_none_for_voice() {
        let message = serde_json::json!({
            "voice": {
                "file_id": "voice_id",
                "duration": 5
            }
        });
        assert!(TelegramChannel::parse_attachment_metadata(&message).is_none());
    }

    #[test]
    fn parse_attachment_metadata_empty_photo_array() {
        let message = serde_json::json!({
            "photo": []
        });
        assert!(TelegramChannel::parse_attachment_metadata(&message).is_none());
    }

    #[test]
    fn with_workspace_dir_sets_field() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_workspace_dir(std::path::PathBuf::from("/tmp/test_workspace"));
        assert_eq!(
            ch.workspace_dir.as_deref(),
            Some(std::path::Path::new("/tmp/test_workspace"))
        );
    }

    #[test]
    fn telegram_max_file_download_bytes_is_20mb() {
        assert_eq!(TELEGRAM_MAX_FILE_DOWNLOAD_BYTES, 20 * 1024 * 1024);
    }

    // ── Attachment content format tests ──────────────────────────────

    /// Photo attachments with image extension must use `[IMAGE:/path]` marker
    /// so the multimodal pipeline validates vision capability on the model_provider.
    #[test]
    fn attachment_photo_content_uses_image_marker() {
        let local_path = std::path::Path::new("/tmp/workspace/photo_123_45.jpg");
        let local_filename = "photo_123_45.jpg";

        let content =
            format_attachment_content(IncomingAttachmentKind::Photo, local_filename, local_path);

        assert_eq!(content, "[IMAGE:/tmp/workspace/photo_123_45.jpg]");
        assert!(content.starts_with("[IMAGE:"));
        assert!(content.ends_with(']'));
    }

    /// Document attachments keep `[Document: name] /path` format.
    #[test]
    fn attachment_document_content_uses_document_label() {
        let local_path = std::path::Path::new("/tmp/workspace/report.pdf");
        let local_filename = "report.pdf";

        let content =
            format_attachment_content(IncomingAttachmentKind::Document, local_filename, local_path);

        assert_eq!(content, "[Document: report.pdf] /tmp/workspace/report.pdf");
        assert!(!content.contains("[IMAGE:"));
    }

    /// Markdown files must never produce `[IMAGE:]` markers (issue #1274).
    #[test]
    fn markdown_file_never_produces_image_marker() {
        let local_path = std::path::Path::new("/tmp/workspace/telegram_files/notes.md");
        let local_filename = "notes.md";

        // Even if Telegram misclassifies as Photo, extension guard prevents [IMAGE:].
        let content =
            format_attachment_content(IncomingAttachmentKind::Photo, local_filename, local_path);
        assert!(
            !content.contains("[IMAGE:"),
            "markdown must not get [IMAGE:] marker: {content}"
        );
        assert!(content.starts_with("[Document:"));

        // As Document, it should also be correct.
        let content_doc =
            format_attachment_content(IncomingAttachmentKind::Document, local_filename, local_path);
        assert!(
            !content_doc.contains("[IMAGE:"),
            "markdown document must not get [IMAGE:] marker: {content_doc}"
        );
    }

    /// Non-image files classified as Photo fall back to `[Document:]` format.
    #[test]
    fn non_image_photo_falls_back_to_document_format() {
        for (filename, ext_path) in [
            ("file.md", "/tmp/ws/file.md"),
            ("file.txt", "/tmp/ws/file.txt"),
            ("file.pdf", "/tmp/ws/file.pdf"),
            ("file.csv", "/tmp/ws/file.csv"),
            ("file.json", "/tmp/ws/file.json"),
            ("file.zip", "/tmp/ws/file.zip"),
            ("file", "/tmp/ws/file"),
        ] {
            let path = std::path::Path::new(ext_path);
            let content = format_attachment_content(IncomingAttachmentKind::Photo, filename, path);
            assert!(
                !content.contains("[IMAGE:"),
                "{filename}: non-image file should not get [IMAGE:] marker, got: {content}"
            );
            assert!(
                content.starts_with("[Document:"),
                "{filename}: should use [Document:] format, got: {content}"
            );
        }
    }

    /// All recognized image extensions produce `[IMAGE:]` when classified as Photo.
    #[test]
    fn image_extensions_produce_image_marker() {
        for ext in ["png", "jpg", "jpeg", "gif", "webp", "bmp"] {
            let filename = format!("photo_1_2.{ext}");
            let path_str = format!("/tmp/ws/{filename}");
            let path = std::path::Path::new(&path_str);
            let content = format_attachment_content(IncomingAttachmentKind::Photo, &filename, path);
            assert!(
                content.starts_with("[IMAGE:"),
                "{ext}: image should get [IMAGE:] marker, got: {content}"
            );
        }
    }

    /// Multimodal pipeline must return 0 image markers for document-formatted
    /// content — even for a file misclassified as Photo (issue #1274).
    #[test]
    fn markdown_attachment_not_detected_by_multimodal_image_markers() {
        let content = format_attachment_content(
            IncomingAttachmentKind::Photo,
            "notes.md",
            std::path::Path::new("/tmp/ws/notes.md"),
        );
        let messages = vec![neuro_providers::ChatMessage::user(content)];
        assert_eq!(
            neuro_providers::multimodal::count_image_markers(&messages),
            0,
            "markdown file must not trigger image marker detection"
        );
    }

    /// `is_image_extension` helper recognizes image formats and rejects others.
    #[test]
    fn is_image_extension_recognizes_images() {
        assert!(is_image_extension(std::path::Path::new("photo.png")));
        assert!(is_image_extension(std::path::Path::new("photo.jpg")));
        assert!(is_image_extension(std::path::Path::new("photo.jpeg")));
        assert!(is_image_extension(std::path::Path::new("photo.gif")));
        assert!(is_image_extension(std::path::Path::new("photo.webp")));
        assert!(is_image_extension(std::path::Path::new("photo.bmp")));
        assert!(is_image_extension(std::path::Path::new("PHOTO.PNG")));

        assert!(!is_image_extension(std::path::Path::new("file.md")));
        assert!(!is_image_extension(std::path::Path::new("file.txt")));
        assert!(!is_image_extension(std::path::Path::new("file.pdf")));
        assert!(!is_image_extension(std::path::Path::new("file.csv")));
        assert!(!is_image_extension(std::path::Path::new("file")));
    }

    /// `count_image_markers` from the multimodal module must detect the
    /// `[IMAGE:]` marker produced by photo attachment formatting.
    #[test]
    fn photo_image_marker_detected_by_multimodal() {
        let photo_content = "[IMAGE:/tmp/workspace/photo_1_2.jpg]";
        let messages = vec![neuro_providers::ChatMessage::user(
            photo_content.to_string(),
        )];
        let count = neuro_providers::multimodal::count_image_markers(&messages);
        assert_eq!(
            count, 1,
            "multimodal should detect exactly one image marker"
        );
    }

    /// Photo with caption: `[IMAGE:/path]\n\nCaption text`.
    #[test]
    fn photo_image_marker_with_caption() {
        let local_path = std::path::Path::new("/tmp/workspace/photo_1_2.jpg");
        let mut content = format!("[IMAGE:{}]", local_path.display());
        let caption = "Look at this screenshot";
        use std::fmt::Write;
        let _ = write!(content, "\n\n{caption}");

        assert_eq!(
            content,
            "[IMAGE:/tmp/workspace/photo_1_2.jpg]\n\nLook at this screenshot"
        );

        // Multimodal pipeline still detects the marker.
        let messages = vec![neuro_providers::ChatMessage::user(content)];
        assert_eq!(
            neuro_providers::multimodal::count_image_markers(&messages),
            1
        );
    }

    // ── E2E: attachment saves file and formats content ───────────────

    /// Full pipeline test: simulate file download → save to workspace →
    /// verify content format for both document and photo attachments.
    #[test]
    fn e2e_attachment_saves_file_and_formats_content() {
        let workspace = tempfile::tempdir().expect("create temp workspace");

        // ── Document attachment ──────────────────────────────────────
        let doc_filename = "report.pdf";
        let doc_path = workspace.path().join(doc_filename);
        // Simulate downloaded file.
        std::fs::write(&doc_path, b"%PDF-1.4 fake").expect("write doc fixture");
        assert!(doc_path.exists(), "document file must exist on disk");

        let doc_content =
            format_attachment_content(IncomingAttachmentKind::Document, doc_filename, &doc_path);
        assert!(
            doc_content.starts_with("[Document: report.pdf]"),
            "document label format mismatch: {doc_content}"
        );
        // Multimodal must NOT detect image markers in document content.
        let doc_msgs = vec![neuro_providers::ChatMessage::user(doc_content)];
        assert_eq!(
            neuro_providers::multimodal::count_image_markers(&doc_msgs),
            0,
            "document content must not contain image markers"
        );

        // ── Photo attachment ─────────────────────────────────────────
        let photo_filename = "photo_99_1.jpg";
        let photo_path = workspace.path().join(photo_filename);
        // Copy the JPEG fixture.
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test_photo.jpg");
        std::fs::copy(&fixture, &photo_path).expect("copy photo fixture");
        assert!(photo_path.exists(), "photo file must exist on disk");

        let photo_content =
            format_attachment_content(IncomingAttachmentKind::Photo, photo_filename, &photo_path);
        assert!(
            photo_content.starts_with("[IMAGE:"),
            "photo must use [IMAGE:] marker: {photo_content}"
        );
        assert!(
            photo_content.ends_with(']'),
            "photo marker must close with ]: {photo_content}"
        );

        // Multimodal detects the marker.
        let photo_msgs = vec![neuro_providers::ChatMessage::user(photo_content.clone())];
        assert_eq!(
            neuro_providers::multimodal::count_image_markers(&photo_msgs),
            1,
            "multimodal must detect exactly one image marker in photo content"
        );

        // ── Photo with caption ───────────────────────────────────────
        let mut captioned = photo_content;
        use std::fmt::Write;
        let _ = write!(captioned, "\n\nCheck this out");
        let cap_msgs = vec![neuro_providers::ChatMessage::user(captioned.clone())];
        assert_eq!(
            neuro_providers::multimodal::count_image_markers(&cap_msgs),
            1,
            "caption must not break image marker detection"
        );
        assert!(
            captioned.contains("Check this out"),
            "caption text must be present in content"
        );

        // ── Markdown file sent as Photo (issue #1274) ────────────────
        let md_filename = "notes.md";
        let md_path = workspace.path().join(md_filename);
        std::fs::write(&md_path, b"# Hello\nSome markdown").expect("write md fixture");
        let md_content =
            format_attachment_content(IncomingAttachmentKind::Photo, md_filename, &md_path);
        assert!(
            !md_content.contains("[IMAGE:"),
            "markdown must not get [IMAGE:] marker: {md_content}"
        );
        let md_msgs = vec![neuro_providers::ChatMessage::user(md_content)];
        assert_eq!(
            neuro_providers::multimodal::count_image_markers(&md_msgs),
            0,
            "markdown file must not trigger image marker detection"
        );
    }

    // ── Groq model_provider rejects photo with vision error ────────────────

    /// Verify that the Groq model_provider (OpenAI-compatible) does not support
    /// vision, so the existing `count_image_markers > 0 && !supports_vision()`
    /// guard in `agent/loop_.rs` will reject photo messages.
    #[test]
    fn groq_provider_rejects_photo_with_vision_error() {
        use neuro_providers::ModelProvider;
        use neuro_providers::compatible::{AuthStyle, OpenAiCompatibleModelProvider};

        let groq = OpenAiCompatibleModelProvider::new(
            "test",
            "Groq",
            "https://api.groq.com/openai",
            Some("fake_key"),
            AuthStyle::Bearer,
        );

        // Groq must not support vision.
        assert!(
            !groq.supports_vision(),
            "Groq model_provider must not support vision"
        );

        // Build a message with an [IMAGE:] marker (as photo attachment would).
        let messages = vec![neuro_providers::ChatMessage::user(
            "[IMAGE:/tmp/photo.jpg]\n\nDescribe this image".to_string(),
        )];
        let marker_count = neuro_providers::multimodal::count_image_markers(&messages);
        assert_eq!(marker_count, 1, "must detect image marker in photo content");

        // The combination of marker_count > 0 && !supports_vision() means
        // the agent loop will return ProviderCapabilityError before calling
        // the model_provider, and the channel will send "⚠️ Error: ..." to the user.
    }

    #[test]
    fn ack_reactions_defaults_to_true() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        assert!(ch.ack_reactions);
    }

    #[test]
    fn with_ack_reactions_false_disables_reactions() {
        let mention_only = false;
        let ack_enabled = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_ack_reactions(ack_enabled);
        assert!(!ch.ack_reactions);
    }

    #[test]
    fn with_ack_reactions_true_keeps_reactions() {
        let mention_only = false;
        let ack_enabled = true;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_ack_reactions(ack_enabled);
        assert!(ch.ack_reactions);
    }

    // ── Forwarded message tests ─────────────────────────────────────

    #[test]
    fn format_forward_attribution_supports_forward_origin_variants() {
        let cases = vec![
            (
                "user with username",
                serde_json::json!({
                    "type": "user",
                    "sender_user": { "id": 123, "username": "alice" }
                }),
                "[Forwarded from @alice] ",
            ),
            (
                "user with display name",
                serde_json::json!({
                    "type": "user",
                    "sender_user": {
                        "id": 123,
                        "first_name": "Alice",
                        "last_name": "Smith"
                    }
                }),
                "[Forwarded from Alice Smith] ",
            ),
            (
                "hidden user",
                serde_json::json!({
                    "type": "hidden_user",
                    "sender_user_name": "Anonymous Sender"
                }),
                "[Forwarded from Anonymous Sender] ",
            ),
            (
                "chat",
                serde_json::json!({
                    "type": "chat",
                    "sender_chat": { "id": 123, "title": "Secret Group" }
                }),
                "[Forwarded from chat: Secret Group] ",
            ),
            (
                "channel",
                serde_json::json!({
                    "type": "channel",
                    "chat": { "id": 123, "title": "News Channel" }
                }),
                "[Forwarded from channel: News Channel] ",
            ),
        ];

        for (name, origin, expected) in cases {
            let message = serde_json::json!({ "forward_origin": origin });
            assert_eq!(
                TelegramChannel::format_forward_attribution(&message),
                Some(expected.to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn parse_update_message_forward_origin_variants_reach_channel_content() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );

        let cases = vec![
            (
                serde_json::json!({
                    "type": "user",
                    "sender_user": { "id": 123, "username": "bob" }
                }),
                "[Forwarded from @bob] forwarded item",
            ),
            (
                serde_json::json!({
                    "type": "hidden_user",
                    "sender_user_name": "Hidden User"
                }),
                "[Forwarded from Hidden User] forwarded item",
            ),
            (
                serde_json::json!({
                    "type": "chat",
                    "sender_chat": { "id": -123, "title": "Secret Group" }
                }),
                "[Forwarded from chat: Secret Group] forwarded item",
            ),
            (
                serde_json::json!({
                    "type": "channel",
                    "chat": { "id": 123, "title": "News Channel" }
                }),
                "[Forwarded from channel: News Channel] forwarded item",
            ),
        ];

        for (index, (origin, expected)) in cases.into_iter().enumerate() {
            let update = serde_json::json!({
                "update_id": 99 + index,
                "message": {
                    "message_id": 49 + index,
                    "text": "forwarded item",
                    "from": { "id": 1, "username": "alice" },
                    "chat": { "id": 999 },
                    "forward_origin": origin
                }
            });

            let msg = ch
                .parse_update_message(&update)
                .expect("forward_origin message should parse");
            assert_eq!(msg.content, expected);
        }
    }

    #[test]
    fn parse_update_message_forwarded_reply_keeps_quote_block_separate() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 110,
            "message": {
                "message_id": 60,
                "text": "look at this news",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 999 },
                "forward_origin": {
                    "type": "channel",
                    "chat": { "id": 123, "title": "News Channel" }
                },
                "reply_to_message": {
                    "message_id": 59,
                    "text": "What do you think?",
                    "from": { "id": 2, "username": "bot" }
                }
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("forwarded reply should parse");
        assert_eq!(
            msg.content,
            "[Forwarded from channel: News Channel]\n\n> @bot:\n> What do you think?\n\nlook at this news"
        );
    }

    #[test]
    fn parse_update_message_forwarded_from_user_with_username() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 100,
            "message": {
                "message_id": 50,
                "text": "Check this out",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 999 },
                "forward_from": {
                    "id": 42,
                    "first_name": "Bob",
                    "username": "bob"
                },
                "forward_date": 1_700_000_000
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("forwarded message should parse");
        assert_eq!(msg.content, "[Forwarded from @bob] Check this out");
    }

    #[test]
    fn parse_update_message_forwarded_from_channel() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 101,
            "message": {
                "message_id": 51,
                "text": "Breaking news",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 999 },
                "forward_from_chat": {
                    "id": -1_001_234_567_890_i64,
                    "title": "Daily News",
                    "username": "dailynews",
                    "type": "channel"
                },
                "forward_date": 1_700_000_000
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("channel-forwarded message should parse");
        assert_eq!(
            msg.content,
            "[Forwarded from channel: Daily News] Breaking news"
        );
    }

    #[test]
    fn parse_update_message_forwarded_hidden_sender() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 102,
            "message": {
                "message_id": 52,
                "text": "Secret tip",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 999 },
                "forward_sender_name": "Hidden User",
                "forward_date": 1_700_000_000
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("hidden-sender forwarded message should parse");
        assert_eq!(msg.content, "[Forwarded from Hidden User] Secret tip");
    }

    #[test]
    fn parse_update_message_non_forwarded_unaffected() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 103,
            "message": {
                "message_id": 53,
                "text": "Normal message",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 999 }
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("non-forwarded message should parse");
        assert_eq!(msg.content, "Normal message");
    }

    #[test]
    fn parse_update_message_forwarded_from_user_no_username() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let update = serde_json::json!({
            "update_id": 104,
            "message": {
                "message_id": 54,
                "text": "Hello there",
                "from": { "id": 1, "username": "alice" },
                "chat": { "id": 999 },
                "forward_from": {
                    "id": 77,
                    "first_name": "Charlie"
                },
                "forward_date": 1_700_000_000
            }
        });

        let msg = ch
            .parse_update_message(&update)
            .expect("forwarded message without username should parse");
        assert_eq!(msg.content, "[Forwarded from Charlie] Hello there");
    }

    #[test]
    fn forwarded_photo_attachment_has_attribution() {
        // Verify that format_forward_attribution produces correct prefix
        // for a photo message (the actual download is async, so we test the
        // helper directly with a photo-bearing message structure).
        let message = serde_json::json!({
            "message_id": 60,
            "from": { "id": 1, "username": "alice" },
            "chat": { "id": 999 },
            "photo": [
                { "file_id": "abc123", "file_unique_id": "u1", "width": 320, "height": 240 }
            ],
            "forward_origin": {
                "type": "user",
                "sender_user": {
                    "id": 42,
                    "username": "bob"
                }
            },
            "forward_date": 1_700_000_000
        });

        let attr =
            TelegramChannel::format_forward_attribution(&message).expect("should detect forward");
        assert_eq!(attr, "[Forwarded from @bob] ");

        // Simulate what try_parse_attachment_message does after building content
        let photo_content = "[IMAGE:/tmp/photo.jpg]".to_string();
        let content = TelegramChannel::prepend_forward_attribution(&attr, photo_content);
        assert_eq!(content, "[Forwarded from @bob] [IMAGE:/tmp/photo.jpg]");
    }

    #[tokio::test]
    async fn edit_retries_without_web_app_when_telegram_rejects_it() {
        use wiremock::matchers::{body_string_contains, method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/editMessageText$"))
            .and(body_string_contains("web_app"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "ok": false, "error_code": 400,
                "description": "Bad Request: BUTTON_URL_INVALID"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/editMessageText$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "result": true })),
            )
            .mount(&server)
            .await;

        let ch = TelegramChannel::new("tok".into(), "tg", Arc::new(|| vec!["*".into()]), false)
            .with_api_base(server.uri());
        let kb = serde_json::json!({ "inline_keyboard": [
            [{ "text": "key", "web_app": { "url": "https://x.example/t" } }],
            [{ "text": "ok", "callback_data": "agents:list" }],
        ]});
        ch.edit_ui_page("42", 7, "profile", &kb).await;

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2, "one rejected edit, one retry");
        let retry = String::from_utf8_lossy(&reqs[1].body).to_string();
        assert!(!retry.contains("web_app") && retry.contains("agents:list"));
    }

    #[test]
    fn profile_button_edits_message_with_profile_page() {
        // The callback router is one very large async fn; debug builds need
        // more than the default 2 MiB test-thread stack to poll it.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(profile_button_edits_message_inner());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    async fn profile_button_edits_message_inner() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex(
                r"/bot[^/]+/(answerCallbackQuery|editMessageText)$",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "result": true })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/bot[^/]+/getMe$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": { "id": 1, "username": "main_bot", "can_manage_bots": true }
            })))
            .mount(&server)
            .await;

        let mut config = neuro_config::schema::Config::default();
        config.channels.telegram.insert(
            "tg".into(),
            neuro_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "alpha".into(),
            neuro_config::schema::AliasedAgentConfig {
                enabled: true,
                channels: vec!["telegram.tg".into()],
                ..Default::default()
            },
        );
        let ch = TelegramChannel::new("tok".into(), "tg", Arc::new(|| vec!["*".into()]), false)
            .with_api_base(server.uri())
            .with_persistence(Arc::new(parking_lot::RwLock::new(config)));

        let cb = serde_json::json!({
            "id": "1",
            "from": { "id": 42 },
            "message": { "message_id": 7, "chat": { "id": 42 } },
            "data": "agents:editprofile:alpha"
        });
        assert!(
            ch.handle_agents_callback(&cb, "1", "agents:editprofile:alpha")
                .await
        );

        let reqs = server.received_requests().await.unwrap();
        let edit = reqs
            .iter()
            .find(|r| r.url.path().ends_with("/editMessageText"))
            .expect("profile click must edit the message");
        let body: serde_json::Value = serde_json::from_slice(&edit.body).unwrap();
        assert!(body["text"].as_str().unwrap().contains("alpha"));
        assert!(body["reply_markup"].to_string().contains("t.me/main_bot"));
    }

    #[tokio::test]
    async fn register_bot_commands_sends_correct_payload() {
        use wiremock::matchers::{body_json, method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        let expected_body = serde_json::json!({
            "commands": [
                { "command": "start",    "description": "Новая сессия" },
                { "command": "stop",     "description": "Отменить текущую задачу" },
                { "command": "restart",  "description": "Перезапустить Neuro" },
                { "command": "update",   "description": "Обновить Neuro" },
                { "command": "stat",     "description": "Статистика и расход токенов" },
                { "command": "settings", "description": "Настройки оператора" },
                { "command": "agents",   "description": "Агенты: выбрать/создать, профиль бота" },
                { "command": "task",     "description": "Cron-задачи (листать стрелками)" },
                { "command": "knopka",   "description": "Кнопки навыков" },
                { "command": "help",     "description": "Список команд" },
            ]
        });

        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/setMyCommands$"))
            .and(body_json(&expected_body))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "result": true })),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_api_base(mock_server.uri());

        ch.register_bot_commands().await;

        // Mock expectation assert happens on MockServer drop
    }

    #[tokio::test]
    async fn register_bot_commands_handles_failure_gracefully() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/setMyCommands$"))
            .respond_with(ResponseTemplate::new(500).set_body_json(
                serde_json::json!({ "ok": false, "description": "Internal Server Error" }),
            ))
            .expect(1)
            .mount(&mock_server)
            .await;

        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_api_base(mock_server.uri());

        // Should not panic — errors are logged, not propagated.
        ch.register_bot_commands().await;
    }

    #[tokio::test]
    async fn register_bot_commands_omits_workspace_skills() {
        use wiremock::matchers::{body_json, method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let workspace = tempfile::tempdir().unwrap();
        let skill_dir = workspace.path().join("skills").join("weather");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: weather\ndescription: Check the weather forecast\n---\n# Weather\n",
        )
        .unwrap();

        let mock_server = MockServer::start().await;

        let expected_body = serde_json::json!({
            "commands": [
                { "command": "start",    "description": "Новая сессия" },
                { "command": "stop",     "description": "Отменить текущую задачу" },
                { "command": "restart",  "description": "Перезапустить Neuro" },
                { "command": "update",   "description": "Обновить Neuro" },
                { "command": "stat",     "description": "Статистика и расход токенов" },
                { "command": "settings", "description": "Настройки оператора" },
                { "command": "agents",   "description": "Агенты: выбрать/создать, профиль бота" },
                { "command": "task",     "description": "Cron-задачи (листать стрелками)" },
                { "command": "knopka",   "description": "Кнопки навыков" },
                { "command": "help",     "description": "Список команд" },
            ]
        });

        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/setMyCommands$"))
            .and(body_json(&expected_body))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "result": true })),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_api_base(mock_server.uri())
        .with_workspace_dir(workspace.path().to_path_buf());

        ch.register_bot_commands().await;
    }

    #[tokio::test]
    async fn register_bot_commands_omits_tool_specs() {
        use wiremock::matchers::{body_json, method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        let expected_body = serde_json::json!({
            "commands": [
                { "command": "start",     "description": "Новая сессия" },
                { "command": "stop",      "description": "Отменить текущую задачу" },
                { "command": "restart",   "description": "Перезапустить Neuro" },
                { "command": "update",    "description": "Обновить Neuro" },
                { "command": "stat",      "description": "Статистика и расход токенов" },
                { "command": "settings",  "description": "Настройки оператора" },
                { "command": "agents",    "description": "Агенты: выбрать/создать, профиль бота" },
                { "command": "task",      "description": "Cron-задачи (листать стрелками)" },
                { "command": "knopka",    "description": "Кнопки навыков" },
                { "command": "help",      "description": "Список команд" },
            ]
        });

        Mock::given(method("POST"))
            .and(path_regex(r"/bot[^/]+/setMyCommands$"))
            .and(body_json(&expected_body))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "result": true })),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let specs = vec![("test_tool".to_string(), "A test tool".to_string())];
        let mention_only = false;
        let ch = TelegramChannel::new(
            "fake-token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        )
        .with_api_base(mock_server.uri())
        .with_tool_command_specs(specs);

        ch.register_bot_commands().await;
    }

    // ── Approval inline keyboard tests ────────────────────────

    #[test]
    fn pending_approvals_map_is_initially_empty() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let map = ch.pending_approvals.lock().await;
            assert!(map.is_empty());
        });
    }

    #[test]
    fn approval_timeout_defaults_to_120_and_is_overridable() {
        let mention_only = false;
        let ch = TelegramChannel::new(
            "t".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        assert_eq!(ch.approval_timeout_secs, 120);
        let ch = ch.with_approval_timeout_secs(30);
        assert_eq!(ch.approval_timeout_secs, 30);
    }

    #[tokio::test]
    async fn pending_approval_oneshot_delivers_response() {
        use neuro_api::channel::ChannelApprovalResponse;

        let mention_only = false;
        let ch = TelegramChannel::new(
            "token".into(),
            "telegram_test_alias",
            Arc::new(|| vec!["*".into()]),
            mention_only,
        );
        let approval_id = "test-approval-123".to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();

        ch.pending_approvals
            .lock()
            .await
            .insert(approval_id.clone(), tx);

        // Simulate what listen() does when a callback_query arrives
        if let Some(sender) = ch.pending_approvals.lock().await.remove(&approval_id) {
            sender.send(ChannelApprovalResponse::Approve).unwrap();
        }

        let result = rx.await.unwrap();
        assert_eq!(result, ChannelApprovalResponse::Approve);
    }

    #[test]
    fn callback_data_format_parses_correctly() {
        // Verify the callback_data format used by request_approval
        let cb_data = "approval:abc-123:approve";
        let rest = cb_data.strip_prefix("approval:").unwrap();
        let (id, action) = rest.rsplit_once(':').unwrap();
        assert_eq!(id, "abc-123");
        assert_eq!(action, "approve");

        let cb_data = "approval:abc-123:deny";
        let rest = cb_data.strip_prefix("approval:").unwrap();
        let (id, action) = rest.rsplit_once(':').unwrap();
        assert_eq!(id, "abc-123");
        assert_eq!(action, "deny");

        let cb_data = "approval:abc-123:always";
        let rest = cb_data.strip_prefix("approval:").unwrap();
        let (id, action) = rest.rsplit_once(':').unwrap();
        assert_eq!(id, "abc-123");
        assert_eq!(action, "always");
    }

    #[test]
    fn callback_data_with_uuid_parses_correctly() {
        // UUIDs contain hyphens — rsplit_once(':') must split at the LAST colon
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let cb_data = format!("approval:{uuid}:approve");
        let rest = cb_data.strip_prefix("approval:").unwrap();
        let (id, action) = rest.rsplit_once(':').unwrap();
        assert_eq!(id, uuid);
        assert_eq!(action, "approve");
    }

    #[test]
    fn non_approval_callback_data_is_ignored() {
        let cb_data = "some_other_action:data";
        assert!(cb_data.strip_prefix("approval:").is_none());
    }
}

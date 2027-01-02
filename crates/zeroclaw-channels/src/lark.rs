use aes::Aes256;
use async_trait::async_trait;
use base64::Engine as _;
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use futures_util::{SinkExt, StreamExt};
use prost::Message as ProstMessage;
use reqwest::multipart::{Form, Part};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::sync::RwLock;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use uuid::Uuid;
use zeroclaw_api::channel::{Channel, ChannelMessage, InboundAck, SendMessage};
use zeroclaw_config::pairing::constant_time_eq;
use zeroclaw_config::schema::StreamMode;

const FEISHU_BASE_URL: &str = "https://open.feishu.cn/open-apis";
const FEISHU_WS_BASE_URL: &str = "https://open.feishu.cn";
const LARK_BASE_URL: &str = "https://open.larksuite.com/open-apis";
const LARK_WS_BASE_URL: &str = "https://open.larksuite.com";

const MAX_LARK_AUDIO_BYTES: u64 = 25 * 1024 * 1024;

fn unicode_to_lark_emoji_type(emoji: &str) -> Option<&'static str> {
    match emoji {
        "👍" => Some("THUMBSUP"),
        "🚫" => Some("No"),
        "⚠️" => Some("Alarm"),
        "👀" => Some("GLANCE"),
        "✅" => Some("DONE"),
        "✔️" => Some("DONE"),
        "❤️" => Some("HEART"),
        "🎉" => Some("PARTY"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LarkPlatform {
    Lark,
    Feishu,
}

impl LarkPlatform {
    fn api_base(self) -> &'static str {
        match self {
            Self::Lark => LARK_BASE_URL,
            Self::Feishu => FEISHU_BASE_URL,
        }
    }

    fn ws_base(self) -> &'static str {
        match self {
            Self::Lark => LARK_WS_BASE_URL,
            Self::Feishu => FEISHU_WS_BASE_URL,
        }
    }

    fn locale_header(self) -> &'static str {
        match self {
            Self::Lark => "en",
            Self::Feishu => "zh",
        }
    }

    fn proxy_service_key(self) -> &'static str {
        match self {
            Self::Lark => "channel.lark",
            Self::Feishu => "channel.feishu",
        }
    }

    fn channel_name(self) -> &'static str {
        // Always "lark" for routing identity. `use_feishu` only selects
        // the API endpoint and display name — the config schema, agent
        // bindings, and peer groups all use `lark.<alias>`.
        "lark"
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Feishu WebSocket long-connection: pbbp2.proto frame codec
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, PartialEq, prost::Message)]
struct PbHeader {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

/// Feishu WS frame (pbbp2.proto).
/// method=0 → CONTROL (ping/pong)  method=1 → DATA (events)
#[derive(Clone, PartialEq, prost::Message)]
struct PbFrame {
    #[prost(uint64, tag = "1")]
    pub seq_id: u64,
    #[prost(uint64, tag = "2")]
    pub log_id: u64,
    #[prost(int32, tag = "3")]
    pub service: i32,
    #[prost(int32, tag = "4")]
    pub method: i32,
    #[prost(message, repeated, tag = "5")]
    pub headers: Vec<PbHeader>,
    #[prost(bytes = "vec", optional, tag = "8")]
    pub payload: Option<Vec<u8>>,
}

impl PbFrame {
    fn header_value<'a>(&'a self, key: &str) -> &'a str {
        self.headers
            .iter()
            .find(|h| h.key == key)
            .map(|h| h.value.as_str())
            .unwrap_or("")
    }
}

/// Server-sent client config (parsed from pong payload)
#[derive(Debug, serde::Deserialize, Default, Clone)]
struct WsClientConfig {
    #[serde(rename = "PingInterval")]
    ping_interval: Option<u64>,
}

/// POST /callback/ws/endpoint response
#[derive(Debug, serde::Deserialize)]
struct WsEndpointResp {
    code: i32,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    data: Option<WsEndpoint>,
}

#[derive(Debug, serde::Deserialize)]
struct WsEndpoint {
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "ClientConfig")]
    client_config: Option<WsClientConfig>,
}

/// LarkEvent envelope (method=1 / type=event payload)
#[derive(Debug, serde::Deserialize)]
struct LarkEvent {
    header: LarkEventHeader,
    event: serde_json::Value,
}

#[derive(Debug, serde::Deserialize)]
struct LarkEventHeader {
    event_type: String,
}

#[derive(Debug, serde::Deserialize)]
struct MsgReceivePayload {
    sender: LarkSender,
    message: LarkMessage,
}

#[derive(Debug, serde::Deserialize)]
struct LarkSender {
    sender_id: LarkSenderId,
    #[serde(default)]
    sender_type: String,
}

#[derive(Debug, serde::Deserialize, Default)]
struct LarkSenderId {
    open_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct LarkMessage {
    message_id: String,
    chat_id: String,
    chat_type: String,
    message_type: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    mentions: Vec<serde_json::Value>,
}

/// Heartbeat timeout for WS connection — must be larger than ping_interval (default 120 s).
/// If no binary frame (pong or event) is received within this window, reconnect.
const WS_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(300);
/// Refresh tenant token this many seconds before the announced expiry.
const LARK_TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(120);
/// Fallback tenant token TTL when `expire`/`expires_in` is absent.
const LARK_DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(7200);
/// Feishu/Lark API business code for expired/invalid tenant access token.
const LARK_INVALID_ACCESS_TOKEN_CODE: i64 = 99_991_663;

/// Feishu/Lark API business code returned when a card PATCH (or any draft
/// message edit) is rate-limited. Treated as a soft-failure: we log a warning
/// but never propagate to the caller, since the user-visible decision is
/// already delivered out-of-band via the approval oneshot.
const LARK_DRAFT_RATE_LIMIT_CODE: i64 = 230_020;

/// Max byte size for a single interactive card's markdown content.
/// Lark card payloads have a ~30 KB limit; leave margin for JSON envelope.
const LARK_CARD_MARKDOWN_MAX_BYTES: usize = 28_000;

/// Maximum image size we will download and inline (10 MiB).
const LARK_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Maximum file size we will download and present as text (512 KiB).
const LARK_FILE_MAX_BYTES: usize = 512 * 1024;

/// Maximum UTF-8 bytes of a text file to inline directly in the message body.
/// Larger text files (up to `limits.max_file_bytes`) are persisted to `lark_files/`
/// alongside the truncated preview when `workspace_dir` is configured.
const LARK_TEXT_INLINE_MAX_BYTES: usize = 50_000;

/// Workspace subdirectory used for persisted inbound Lark/Feishu attachments.
const LARK_FILES_SUBDIR: &str = "lark_files";

/// Upper bound on a generated filename inside `lark_files/` (below POSIX NAME_MAX).
const LARK_SAVED_NAME_MAX_BYTES: usize = 200;

/// Upper bound on each sanitized identifier segment (`message_id` / resource key).
const LARK_SAVED_STEM_PART_MAX_CHARS: usize = 24;

/// Deadline for one inbound attachment download (token fetch, resource request,
/// and body read) before falling back to the existing failure marker.
const LARK_ATTACHMENT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Live-resolved inbound attachment byte limits for a Lark/Feishu channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LarkAttachmentLimits {
    pub max_image_bytes: usize,
    pub max_file_bytes: usize,
    pub max_audio_bytes: u64,
}

impl Default for LarkAttachmentLimits {
    fn default() -> Self {
        Self {
            max_image_bytes: LARK_IMAGE_MAX_BYTES,
            max_file_bytes: LARK_FILE_MAX_BYTES,
            max_audio_bytes: MAX_LARK_AUDIO_BYTES,
        }
    }
}

impl LarkAttachmentLimits {
    pub fn from_optional(
        max_image_bytes: Option<usize>,
        max_file_bytes: Option<usize>,
        max_audio_bytes: Option<u64>,
    ) -> Self {
        Self {
            max_image_bytes: max_image_bytes.unwrap_or(LARK_IMAGE_MAX_BYTES),
            max_file_bytes: max_file_bytes.unwrap_or(LARK_FILE_MAX_BYTES),
            max_audio_bytes: max_audio_bytes.unwrap_or(MAX_LARK_AUDIO_BYTES),
        }
    }
}

/// Supported image MIME types and their saved-file extensions. This is the
/// single source for both support checks and generated image filenames.
const LARK_SUPPORTED_IMAGE_MIMES: &[(&str, &str)] = &[
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
    ("image/bmp", "bmp"),
];

fn lark_image_extension(mime: &str) -> Option<&'static str> {
    LARK_SUPPORTED_IMAGE_MIMES
        .iter()
        .find_map(|(supported, ext)| (*supported == mime).then_some(*ext))
}

fn lark_stem_part(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(max_chars)
        .collect()
}

/// Build a collision-resistant ASCII prefix from `(message_id, resource_key)`.
fn lark_storage_prefix(message_id: &str, resource_key: &str) -> String {
    use std::fmt::Write as _;

    let msg_part = lark_stem_part(message_id, LARK_SAVED_STEM_PART_MAX_CHARS);
    let key_part = lark_stem_part(resource_key, LARK_SAVED_STEM_PART_MAX_CHARS);
    let mut hasher = Sha256::new();
    hasher.update(message_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(resource_key.as_bytes());
    let digest = hasher.finalize();
    let mut hex_digest = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        let _ = write!(hex_digest, "{byte:02x}");
    }
    match (msg_part.is_empty(), key_part.is_empty()) {
        (true, true) => format!("lark-{hex_digest}"),
        (false, true) => format!("{msg_part}-{hex_digest}"),
        (true, false) => format!("{key_part}-{hex_digest}"),
        (false, false) => format!("{msg_part}_{key_part}-{hex_digest}"),
    }
}

/// Strip directory separators, marker brackets, control characters, and
/// leading dots from a sender-supplied attachment filename, bounding length
/// without splitting UTF-8 characters while preserving short extensions.
fn sanitize_lark_file_name(file_name: &str, max_bytes: usize) -> String {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '[' | ']' | '`') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.');
    if cleaned.is_empty() {
        return "attachment".to_string();
    }
    if cleaned.len() <= max_bytes {
        return cleaned.to_string();
    }
    let ext = Path::new(cleaned)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| e.len() <= 10 && e.len() < max_bytes)
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let keep = cleaned.floor_char_boundary(max_bytes.saturating_sub(ext.len()));
    format!("{}{ext}", cleaned.get(..keep).unwrap_or_default())
}

/// Extension for the markdown preview fence of an inline text attachment.
/// Only short ASCII alphanumeric extensions are emitted so sender-controlled
/// text cannot inject fence syntax.
fn lark_preview_extension(safe_name: &str) -> &str {
    safe_name
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or("text")
}

/// Create `{workspace_dir}/lark_files` and return its canonical path, refusing
/// symlinks and any path that resolves outside the workspace.
async fn lark_files_dir(workspace_dir: &Path) -> std::io::Result<PathBuf> {
    let save_dir = workspace_dir.join(LARK_FILES_SUBDIR);
    // Reject a symlink at `lark_files` before `create_dir_all` so even a
    // dangling symlink cannot create a directory outside the workspace.
    if let Ok(meta) = fs::symlink_metadata(&save_dir).await
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::other(
            "lark_files directory must not be a symlink",
        ));
    }
    fs::create_dir_all(&save_dir).await?;
    let workspace_root = fs::canonicalize(workspace_dir).await?;
    let save_dir = fs::canonicalize(&save_dir).await?;
    if !save_dir.starts_with(&workspace_root) {
        return Err(std::io::Error::other(
            "lark_files directory resolves outside the workspace",
        ));
    }
    Ok(save_dir)
}

/// Removes an unfinished inbound save unless the guard is disarmed.
///
/// Attachment downloads run under `tokio::time::timeout`. If the deadline
/// fires while writing or flushing, the future is dropped instead of reaching
/// the error branch, so cleanup has to happen in `Drop`.
struct PendingLarkSave {
    path: PathBuf,
    committed: bool,
}

impl PendingLarkSave {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn disarm(&mut self) {
        self.committed = true;
    }
}

impl Drop for PendingLarkSave {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Persist inbound attachment bytes under `{workspace_dir}/lark_files/`,
/// never overwriting an existing file. Returns `(canonical_path, safe_name)`.
async fn save_inbound_lark_bytes(
    workspace_dir: &Path,
    message_id: &str,
    resource_key: &str,
    file_name: &str,
    data: &[u8],
) -> std::io::Result<(PathBuf, String)> {
    use tokio::io::AsyncWriteExt as _;

    let save_dir = lark_files_dir(workspace_dir).await?;
    let base_prefix = lark_storage_prefix(message_id, resource_key);

    for attempt in 0..100u32 {
        let prefix = if attempt == 0 {
            base_prefix.clone()
        } else {
            format!("{base_prefix}-{attempt}")
        };
        let max_name_bytes = LARK_SAVED_NAME_MAX_BYTES.saturating_sub(prefix.len() + 1);
        let safe_name = sanitize_lark_file_name(file_name, max_name_bytes);
        let path = save_dir.join(format!("{prefix}_{safe_name}"));
        match fs::symlink_metadata(&path).await {
            Ok(meta) if meta.file_type().is_file() && meta.len() == data.len() as u64 => {
                if let Ok(existing) = fs::read(&path).await
                    && existing.as_slice() == data
                {
                    // A webhook retry for the same message/resource reuses an
                    // unmodified completed save, including a numbered copy made
                    // after an earlier file was edited, instead of accumulating
                    // more copies.
                    return Ok((path, safe_name));
                }
                continue;
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut pending = PendingLarkSave::new(path.clone());
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                pending.disarm();
                continue;
            }
            Err(e) => {
                pending.disarm();
                return Err(e);
            }
        };
        let written = async {
            file.write_all(data).await?;
            file.flush().await
        }
        .await;
        if let Err(e) = written {
            drop(file);
            return Err(e);
        }
        pending.disarm();
        return Ok((path, safe_name));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free file name for the Lark attachment",
    ))
}

enum ReadBytesOutcome {
    Complete(Vec<u8>),
    TooLarge,
}

fn lark_is_image_content_type(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().to_ascii_lowercase().starts_with("image/"))
}

/// Stream response body bytes up to `max_bytes`, stopping before extending the
/// buffer past the limit.
async fn read_lark_body_with_limit(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<ReadBytesOutcome, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let remaining = max_bytes.saturating_sub(body.len());
        if chunk.len() > remaining {
            return Ok(ReadBytesOutcome::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(ReadBytesOutcome::Complete(body))
}

/// Returns true when the WebSocket frame indicates live traffic that should
/// refresh the heartbeat watchdog.
fn should_refresh_last_recv(msg: &WsMsg) -> bool {
    matches!(msg, WsMsg::Binary(_) | WsMsg::Ping(_) | WsMsg::Pong(_))
}

async fn send_lark_ws_ack<W>(write: &mut W, frame: &PbFrame)
where
    W: futures_util::Sink<WsMsg> + Unpin,
{
    let mut ack = frame.clone();
    ack.payload = Some(br#"{"code":200,"headers":{},"data":[]}"#.to_vec());
    ack.headers.push(PbHeader {
        key: "biz_rt".into(),
        value: "0".into(),
    });
    let _ = write.send(WsMsg::Binary(ack.encode_to_vec().into())).await;
}

// message_id → (fragment_slots, created_at) for multi-part reassembly
type FragEntry = (Vec<Option<Vec<u8>>>, Instant);

/// Most fragments a WS DATA frame may announce in its `sum` header. The
/// count sizes the reassembly slots before any fragment arrives, so a frame
/// claiming more is dropped as malformed.
const MAX_LARK_WS_FRAGMENTS: usize = 1024;

/// Bounded queue of accepted inbound messages awaiting delivery to the channel.
/// Attachment downloads run on a single ordered worker so socket reads and
/// webhook responses do not wait on them.
const LARK_INBOUND_QUEUE_CAPACITY: usize = 64;

fn current_unix_timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Feed one WS DATA frame into fragment reassembly. `sum` is the frame's raw
/// `sum` header, empty when the frame has none. Returns the message payload
/// once all announced fragments have arrived, or `None` while some are still
/// missing or when the frame is dropped as malformed.
fn reassemble_lark_ws_frame(
    frag_cache: &mut HashMap<String, FragEntry>,
    msg_id: &str,
    sum: &str,
    seq_num: usize,
    payload: Option<&[u8]>,
) -> Option<Vec<u8>> {
    // A frame without the header is one whole message; a header that is not
    // a count is malformed.
    let sum = if sum.is_empty() {
        1
    } else if let Ok(sum) = sum.parse::<usize>() {
        sum
    } else {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure),
            "fragment count is not a number; frame dropped"
        );
        return None;
    };
    let sum = if sum == 0 { 1 } else { sum };
    // The announced count is checked before anything else can make the frame
    // count as a complete payload.
    if sum > MAX_LARK_WS_FRAGMENTS {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"sum": sum, "max": MAX_LARK_WS_FRAGMENTS})),
            "fragment count over limit; frame dropped"
        );
        return None;
    }
    if sum == 1 || msg_id.is_empty() || seq_num >= sum {
        return Some(payload.unwrap_or_default().to_vec());
    }
    let entry = frag_cache
        .entry(msg_id.to_string())
        .or_insert_with(|| (vec![None; sum], Instant::now()));
    if entry.0.len() != sum {
        *entry = (vec![None; sum], Instant::now());
    }
    entry.0[seq_num] = payload.map(<[u8]>::to_vec);
    if entry.0.iter().all(|s| s.is_some()) {
        let full: Vec<u8> = entry
            .0
            .iter()
            .flat_map(|s| s.as_deref().unwrap_or(&[]))
            .copied()
            .collect();
        frag_cache.remove(msg_id);
        Some(full)
    } else {
        None
    }
}

/// Build an interactive card JSON string with a single markdown element.
/// Uses Card JSON 2.0 structure so that headings, tables, blockquotes,
/// and inline code render correctly.
fn build_card_content(markdown: &str) -> String {
    serde_json::json!({
        "schema": "2.0",
        "body": {
            "elements": [{
                "tag": "markdown",
                "content": markdown
            }]
        }
    })
    .to_string()
}

fn build_approval_card(
    approval_id: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
) -> serde_json::Value {
    // Two pending cards from one turn are otherwise identical until tapped.
    // The shared line is newline-terminated; Lark's markdown needs the blank
    // line to render it as its own paragraph, and an empty line stays empty.
    let position_line = match crate::util::approval_position_line(position).as_str() {
        "" => String::new(),
        line => format!("{line}\n"),
    };
    let make_button = |label: &str, button_type: &str, decision: &str| {
        serde_json::json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": label },
            "type": button_type,
            "behaviors": [{
                "type": "callback",
                "value": {
                    "approval_id": approval_id,
                    "decision": decision
                }
            }]
        })
    };

    serde_json::json!({
        "schema": "2.0",
        "config": { "wide_screen_mode": true },
        "header": {
            "template": "orange",
            "title": {
                "tag": "plain_text",
                "content": "🔧 Tool approval required"
            }
        },
        "body": {
            "elements": [
                {
                    "tag": "markdown",
                    "content": format!("{position_line}**Tool:** `{tool_name}`\n\n{arguments_summary}")
                },
                {
                    "tag": "column_set",
                    "flex_mode": "stretch",
                    "columns": [
                        { "tag": "column", "elements": [
                            make_button("✅ Approve", "primary_filled", "approve")
                        ]},
                        { "tag": "column", "elements": [
                            make_button("❌ Deny", "danger_filled", "deny")
                        ]},
                        { "tag": "column", "elements": [
                            make_button("✅✅ Always", "default", "always")
                        ]}
                    ]
                }
            ]
        }
    })
}

fn build_resolved_approval_card(
    tool_name: &str,
    arguments_summary: &str,
    decision: zeroclaw_api::channel::ChannelApprovalResponse,
) -> serde_json::Value {
    use zeroclaw_api::channel::ChannelApprovalResponse;

    let (banner_emoji, banner_text, header_template) = match decision {
        ChannelApprovalResponse::Approve => ("✅", "Approved", "green"),
        ChannelApprovalResponse::AlwaysApprove => ("✅✅", "Approved (always)", "green"),
        ChannelApprovalResponse::Deny => ("❌", "Denied", "red"),
        ChannelApprovalResponse::DenyWithEdit { .. } => ("❌", "Denied", "red"),
    };

    serde_json::json!({
        "schema": "2.0",
        "config": { "wide_screen_mode": true },
        "header": {
            "template": header_template,
            "title": {
                "tag": "plain_text",
                "content": format!("{banner_emoji} Tool approval — {banner_text}")
            }
        },
        "body": {
            "elements": [
                {
                    "tag": "markdown",
                    "content": format!(
                        "**Tool:** `{tool_name}`\n\n{arguments_summary}\n\n---\n\n**{banner_emoji} {banner_text}**"
                    )
                }
            ]
        }
    })
}

fn sanitize_card_action_payload(event_payload: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;

    let mut sanitized = event_payload.clone();

    // Top-level callback verification token.
    if let Some(token) = sanitized.get_mut("token")
        && !token.is_null()
    {
        *token = Value::String("REDACTED_TOKEN".to_string());
    }

    // operator.* identifiers — only overwrite keys that are actually present
    // so the sanitized payload still reflects production shape (don't
    // invent fields that the real event didn't carry).
    if let Some(Value::Object(operator)) = sanitized.get_mut("operator") {
        for (key, placeholder) in [
            ("open_id", "REDACTED_OPERATOR_OPEN_ID"),
            ("union_id", "REDACTED_OPERATOR_UNION_ID"),
            ("user_id", "REDACTED_OPERATOR_USER_ID"),
            ("tenant_key", "REDACTED_OPERATOR_TENANT_KEY"),
        ] {
            if operator.contains_key(key) {
                operator.insert(key.to_string(), Value::String(placeholder.to_string()));
            }
        }
    }

    // context.open_* identifiers.
    if let Some(Value::Object(context)) = sanitized.get_mut("context") {
        for (key, placeholder) in [
            ("open_chat_id", "REDACTED_OPEN_CHAT_ID"),
            ("open_message_id", "REDACTED_OPEN_MESSAGE_ID"),
        ] {
            if context.contains_key(key) {
                context.insert(key.to_string(), Value::String(placeholder.to_string()));
            }
        }
    }

    sanitized
}

/// Build the full message body for sending an interactive card message.
fn build_interactive_card_body(recipient: &str, markdown: &str) -> serde_json::Value {
    serde_json::json!({
        "receive_id": recipient,
        "msg_type": "interactive",
        "content": build_card_content(markdown),
    })
}

fn truncate_card_markdown(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let suffix = "\n\n…_(updating)_";
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(text.get(..end).unwrap_or_default());
    out.push_str(suffix);
    out
}

/// Split markdown content into chunks that fit within the card size limit.
/// Splits on line boundaries to avoid breaking markdown syntax.
fn split_markdown_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.len() <= max_bytes || max_bytes == 0 {
        return vec![text];
    }

    let mut chunks = Vec::new();
    let mut start = 0;

    // `start` stays on a char boundary: it only ever takes a value checked
    // with `is_char_boundary` below, or one whole character past the last.
    while let Some(rest) = text.get(start..).filter(|rest| !rest.is_empty()) {
        if text.len() - start <= max_bytes {
            chunks.push(rest);
            break;
        }

        // Never cut at `start + max_bytes` directly: that byte may fall inside
        // a multi-byte UTF-8 character. Walk back to the nearest character
        // boundary first, then prefer a newline within the safe region.
        let requested_end = start + max_bytes;
        let end = (start..=requested_end)
            .rev()
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(start);

        if end <= start {
            // `max_bytes` is smaller than the next character. Emit one whole
            // character so the loop always makes progress.
            let next = start + rest.chars().next().map_or(0, char::len_utf8);
            chunks.push(text.get(start..next).unwrap_or_default());
            start = next;
            continue;
        }

        let search_region = text.get(start..end).unwrap_or_default();
        let split_at = search_region
            .rfind('\n')
            .map(|pos| start + pos + 1)
            .unwrap_or(end);

        if split_at <= start {
            chunks.push(text.get(start..end).unwrap_or_default());
            start = end;
        } else {
            chunks.push(text.get(start..split_at).unwrap_or_default());
            start = split_at;
        }
    }

    chunks
}

/// Room kept free in each chunk of a fenced message for the fence that closes
/// a code block at the end of one card and the one that reopens it at the
/// start of the next.
const LARK_FENCE_RESERVE: usize = 32;
/// Longest opening fence line (with its language tag) repeated when a code
/// block is reopened; a longer one is reopened as a bare fence.
const LARK_MAX_REOPEN_FENCE_BYTES: usize = 24;

/// Split card markdown like [`split_markdown_chunks`], but keep fenced code
/// blocks intact per card. Every chunk is rendered as its own card, so a code
/// block cut across chunks is closed at the end of each one and reopened
/// (with its language tag) at the start of the next.
fn split_card_markdown(text: &str, max_bytes: usize) -> Vec<String> {
    if text.len() <= max_bytes || !text.contains("```") || max_bytes <= LARK_FENCE_RESERVE * 2 {
        return split_markdown_chunks(text, max_bytes)
            .into_iter()
            .map(str::to_string)
            .collect();
    }

    let mut chunks = Vec::new();
    let mut open_fence: Option<String> = None;
    for piece in split_markdown_chunks(text, max_bytes - LARK_FENCE_RESERVE) {
        let mut chunk = String::with_capacity(piece.len() + LARK_FENCE_RESERVE);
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
                    && trimmed.len() <= LARK_MAX_REOPEN_FENCE_BYTES =>
                {
                    Some(trimmed.to_string())
                }
                None => Some("```".to_string()),
            };
        }
        chunk.push_str(piece);
        if open_fence.is_some() {
            if !chunk.ends_with('\n') {
                chunk.push('\n');
            }
            chunk.push_str("```");
        }
        chunks.push(chunk);
    }
    chunks
}

#[derive(Debug, Clone)]
struct CachedTenantToken {
    value: String,
    refresh_after: Instant,
}

fn extract_lark_response_code(body: &serde_json::Value) -> Option<i64> {
    body.get("code").and_then(|c| c.as_i64())
}

fn is_lark_invalid_access_token(body: &serde_json::Value) -> bool {
    extract_lark_response_code(body) == Some(LARK_INVALID_ACCESS_TOKEN_CODE)
}

fn should_refresh_lark_tenant_token(status: reqwest::StatusCode, body: &serde_json::Value) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED || is_lark_invalid_access_token(body)
}

fn extract_lark_token_ttl_seconds(body: &serde_json::Value) -> u64 {
    let ttl = body
        .get("expire")
        .or_else(|| body.get("expires_in"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            body.get("expire")
                .or_else(|| body.get("expires_in"))
                .and_then(|v| v.as_i64())
                .and_then(|v| u64::try_from(v).ok())
        })
        .unwrap_or(LARK_DEFAULT_TOKEN_TTL.as_secs());
    ttl.max(1)
}

fn next_token_refresh_deadline(now: Instant, ttl_seconds: u64) -> Instant {
    let ttl = Duration::from_secs(ttl_seconds.max(1));
    let refresh_in = ttl
        .checked_sub(LARK_TOKEN_REFRESH_SKEW)
        .unwrap_or(Duration::from_secs(1));
    now + refresh_in
}

fn ensure_lark_send_success(
    status: reqwest::StatusCode,
    body: &serde_json::Value,
    context: &str,
) -> anyhow::Result<()> {
    if !status.is_success() {
        anyhow::bail!("send failed {context}: status={status}, body={body}");
    }

    let code = extract_lark_response_code(body).unwrap_or(0);
    if code != 0 {
        anyhow::bail!("send failed {context}: code={code}, body={body}");
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LarkOutgoingMediaKind {
    Image,
    File { file_type: &'static str },
}

impl LarkOutgoingMediaKind {
    fn from_marker_kind(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_uppercase().as_str() {
            "IMAGE" | "PHOTO" => Some(Self::Image),
            "DOCUMENT" | "FILE" => Some(Self::File {
                file_type: "stream",
            }),
            "VIDEO" => Some(Self::File { file_type: "mp4" }),
            "AUDIO" | "VOICE" => Some(Self::File { file_type: "opus" }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct LarkOutgoingMediaMarker {
    kind: LarkOutgoingMediaKind,
    target: String,
}

#[derive(Debug, Clone)]
struct LarkResolvedMediaMarker {
    kind: LarkOutgoingMediaKind,
    path: PathBuf,
    file_name: String,
}

#[derive(Debug, Clone)]
struct LarkPreparedMediaMessage {
    msg_type: &'static str,
    content: serde_json::Value,
}

fn lark_outgoing_media_from_marker(
    kind: String,
    target: String,
) -> Option<LarkOutgoingMediaMarker> {
    Some(LarkOutgoingMediaMarker {
        kind: LarkOutgoingMediaKind::from_marker_kind(&kind)?,
        target,
    })
}

fn validate_lark_marker_target(
    target: &str,
    workspace_dir: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Lark/Feishu marker target is empty");
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("file:")
        || lower.contains("://")
    {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"reason": "disallowed_scheme"})),
            "lark: marker target uses disallowed scheme"
        );
        anyhow::bail!("Lark/Feishu marker target uses a disallowed scheme");
    }

    let workspace = workspace_dir.ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"reason": "no_workspace_dir"})),
            "lark: local marker target has no workspace_dir"
        );
        anyhow::Error::msg("Lark/Feishu channel was started without a workspace_dir")
    })?;

    let workspace_canon = std::fs::canonicalize(workspace).map_err(|err| {
        anyhow::Error::msg(format!(
            "canonicalize Lark/Feishu workspace_dir failed: {err}"
        ))
    })?;
    let (candidate, _) = crate::util::check_workspace_attachment_path(
        Path::new(trimmed),
        workspace,
        &workspace_canon,
    )
    .ok_or_else(|| {
        anyhow::Error::msg("Lark/Feishu marker target resolves outside workspace_dir")
    })?;

    let candidate = std::fs::canonicalize(&candidate).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"reason": "not_found"})),
                "lark: marker target not found on disk"
            );
            anyhow::Error::msg("Lark/Feishu marker target not found on disk")
        } else {
            anyhow::Error::msg(format!(
                "canonicalize Lark/Feishu marker target failed: {err}"
            ))
        }
    })?;

    if !candidate.starts_with(&workspace_canon) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"reason": "outside_workspace"})),
            "lark: marker target escapes workspace_dir"
        );
        anyhow::bail!("Lark/Feishu marker target resolves outside workspace_dir");
    }

    Ok(candidate)
}

fn resolve_lark_media_marker(
    marker: &LarkOutgoingMediaMarker,
    workspace_dir: Option<&Path>,
) -> anyhow::Result<LarkResolvedMediaMarker> {
    let path = validate_lark_marker_target(&marker.target, workspace_dir)?;
    let metadata = std::fs::metadata(&path).map_err(|err| {
        anyhow::Error::msg(format!(
            "read Lark/Feishu marker target metadata failed: {err}"
        ))
    })?;
    if !metadata.is_file() {
        anyhow::bail!("Lark/Feishu marker target is not a file");
    }
    if metadata.len() == 0 {
        anyhow::bail!("Lark/Feishu marker target is empty");
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment")
        .to_string();

    Ok(LarkResolvedMediaMarker {
        kind: marker.kind,
        path,
        file_name,
    })
}

async fn build_lark_image_upload_form(marker: &LarkResolvedMediaMarker) -> anyhow::Result<Form> {
    let bytes = fs::read(&marker.path).await.map_err(|err| {
        anyhow::Error::msg(format!(
            "read Lark/Feishu image marker target failed: {err}"
        ))
    })?;
    Ok(Form::new().text("image_type", "message").part(
        "image",
        Part::bytes(bytes).file_name(marker.file_name.clone()),
    ))
}

async fn build_lark_file_upload_form(
    marker: &LarkResolvedMediaMarker,
    file_type: &'static str,
) -> anyhow::Result<Form> {
    let bytes = fs::read(&marker.path).await.map_err(|err| {
        anyhow::Error::msg(format!("read Lark/Feishu file marker target failed: {err}"))
    })?;
    Ok(Form::new()
        .text("file_type", file_type)
        .text("file_name", marker.file_name.clone())
        .part(
            "file",
            Part::bytes(bytes).file_name(marker.file_name.clone()),
        ))
}

/// State carried between sending an approval card and the user's click.
/// Used to (a) wake the awaiting future via `sender` and (b) re-render
/// the card after the click so the buttons disappear.
struct PendingApproval {
    sender: tokio::sync::oneshot::Sender<zeroclaw_api::channel::ChannelApprovalResponse>,
    destination: String,
    /// `data.message_id` returned by the send-card POST. Empty string is a
    /// sentinel meaning "card was sent but message_id was missing from the
    /// response" — handler will skip the post-click PATCH in that case.
    message_id: String,
    tool_name: String,
    arguments_summary: String,
}

/// Per-message inbound fast-ack state: the acknowledgement emoji this instance
/// posted and the task that posts it, keyed by message id.
type InboundAckEntry = (String, tokio::task::JoinHandle<()>, Instant);

/// Most inbound fast-ack records kept for messages the orchestrator has not
/// taken back yet. Above the orchestrator's pending-turn limit (100), so a
/// message still queued behind a long turn is never evicted; only records for
/// messages that were never handled are dropped, oldest first.
const INBOUND_ACK_CAPACITY: usize = 256;

/// Per-message inbound fast-ack state, keyed by message id.
type InboundAckEmojis = std::sync::Mutex<std::collections::HashMap<String, InboundAckEntry>>;

#[derive(Clone)]
pub struct LarkChannel {
    app_id: String,
    app_secret: String,
    encrypt_key: Option<String>,
    verification_token: String,
    port: Option<u16>,
    /// The alias key under `[channels.lark.<alias>]` this handle is bound to.
    /// Used to scope peer-group writes and resolver lookups. (Pre-V3 Feishu
    /// blocks are folded into `[channels.lark]` with `use_feishu = true`.)
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Bot open_id resolved at runtime via `/bot/v3/info`.
    resolved_bot_open_id: Arc<StdRwLock<Option<String>>>,
    mention_only: bool,
    /// Platform variant: Lark (international) or Feishu (CN).
    platform: LarkPlatform,
    /// How to receive events: WebSocket long-connection or HTTP webhook.
    receive_mode: zeroclaw_config::schema::LarkReceiveMode,
    /// Cached tenant access token
    tenant_token: Arc<RwLock<Option<CachedTenantToken>>>,
    /// Dedup set: inbound message_ids seen in last ~30 min to prevent
    /// double-dispatch across WebSocket and webhook receive paths.
    seen_message_ids: Arc<RwLock<HashMap<String, Instant>>>,
    /// Per-channel proxy URL override.
    proxy_url: Option<String>,
    /// Workspace root that bounds outbound media marker reads and inbound
    /// attachment persistence. The orchestrator sets it only when an enabled
    /// agent owns `"lark.<alias>"`; approval-only aliases leave it unset.
    workspace_dir: Option<PathBuf>,
    transcription: Option<zeroclaw_config::schema::TranscriptionConfig>,
    transcription_manager: Option<Arc<zeroclaw_providers::transcription::TranscriptionManager>>,
    /// In-flight approval requests keyed by `approval_id` (UUID v4).
    /// Populated by `request_approval`, drained by `handle_card_action_event`.
    pending_approvals: Arc<tokio::sync::Mutex<std::collections::HashMap<String, PendingApproval>>>,
    approval_timeout_secs: u64,
    per_user_session: bool,
    /// Whether to add acknowledgement reactions (👀, ✅, ⚠️) to incoming
    /// messages. Set by the orchestrator from the per-channel
    /// `[channels.lark.<alias>].ack_reactions` override, falling back to
    /// `[channels].ack_reactions`. Default `true`.
    ack_reactions: bool,
    /// Resolves the in-progress acknowledgement emoji for the inbound
    /// fast-ack from the canonical live config for this instance's alias, per
    /// message. The orchestrator supplies the same resolver it uses for the
    /// add/remove lifecycle, so the reaction this channel adds is the one the
    /// orchestrator later withdraws. An empty result disables the fast-ack.
    ack_emoji_resolver: Arc<dyn Fn() -> String + Send + Sync>,
    reaction_ids: Arc<tokio::sync::Mutex<std::collections::HashMap<(String, String), String>>>,
    /// In-progress acknowledgement emoji this instance posted for each inbound
    /// message, keyed by message id, recorded when the inbound fast-ack is
    /// scheduled and taken back by the orchestrator before it withdraws the
    /// acknowledgement. The channel is the canonical source of the emoji it
    /// actually added, so a configured value that changed between receipt and
    /// cleanup cannot strand the reaction. Per-message state only; the
    /// configured emoji still comes from live config at use time.
    inbound_ack_emojis: Arc<InboundAckEmojis>,
    stream_mode: StreamMode,
    /// Minimum interval between consecutive PATCH edits of the same draft
    /// card. Tunes to Feishu's 5 QPS per-message cap. Set by the
    /// orchestrator from `[channels.lark.<alias>].draft_update_interval_ms`
    /// via [`Self::with_streaming`].
    draft_update_interval_ms: u64,
    /// Resolver that reads the channel's current inbound attachment byte
    /// limits from canonical live config on each download.
    attachment_limits_resolver: Arc<dyn Fn() -> LarkAttachmentLimits + Send + Sync>,
    last_draft_edit: Arc<tokio::sync::Mutex<HashMap<String, Instant>>>,
    #[cfg(test)]
    api_base_override: Option<String>,
    #[cfg(test)]
    attachment_download_timeout_override: Option<Duration>,
}

#[derive(Clone)]
struct LarkHttpAppState {
    verification_token: String,
    channel: Arc<LarkChannel>,
    outbound_tx: tokio::sync::mpsc::Sender<PendingInboundMessage>,
}

impl LarkHttpAppState {
    fn new(
        verification_token: String,
        channel: Arc<LarkChannel>,
        tx: tokio::sync::mpsc::Sender<ChannelMessage>,
    ) -> Self {
        let (outbound_tx, outbound_rx) = tokio::sync::mpsc::channel(LARK_INBOUND_QUEUE_CAPACITY);
        let worker_channel = (*channel).clone();
        let _worker = zeroclaw_spawn::spawn!(level = DEBUG, async move {
            run_inbound_worker(worker_channel, outbound_rx, tx).await;
        });
        Self {
            verification_token,
            channel,
            outbound_tx,
        }
    }
}

fn lark_webhook_auth_configured(verification_token: &str, encrypt_key: Option<&str>) -> bool {
    !verification_token.is_empty() || encrypt_key.is_some_and(|key| !key.is_empty())
}

/// Verify an incoming Lark verification token against the configured token.
/// Missing, null, non-string, and empty incoming tokens are rejected; an empty
/// configured token also rejects all token-authenticated requests.
fn verify_challenge_token(incoming: Option<&serde_json::Value>, configured: &str) -> bool {
    incoming
        .and_then(serde_json::Value::as_str)
        .is_some_and(|token| {
            !token.is_empty() && !configured.is_empty() && constant_time_eq(token, configured)
        })
}

/// Compare a computed Lark/Feishu SHA-256 hex digest with the
/// attacker-controlled `x-lark-signature` header without short-circuiting.
/// Missing, non-hex, or wrong-length signatures fail closed before the
/// secret-bearing comparison.
fn lark_signed_webhook_digest_eq(expected_hex: &str, provided: &str) -> bool {
    let Some(normalized) = normalize_lark_hex_digest(provided) else {
        return false;
    };
    constant_time_eq(expected_hex, &normalized)
}

fn normalize_lark_hex_digest(value: &str) -> Option<String> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

fn lark_webhook_is_encrypted(payload: &serde_json::Value) -> bool {
    payload
        .get("encrypt")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

fn verify_lark_webhook_request(
    verification_token: &str,
    encrypt_key: Option<&str>,
    headers: &axum::http::HeaderMap,
    body: &[u8],
    payload: &serde_json::Value,
) -> bool {
    let timestamp = headers
        .get("x-lark-request-timestamp")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty());
    let nonce = headers
        .get("x-lark-request-nonce")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty());
    let signature = headers
        .get("x-lark-signature")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let raw_envelope = serde_json::from_slice::<serde_json::Value>(body).ok();
    let encrypted = raw_envelope.as_ref().is_some_and(lark_webhook_is_encrypted);

    let has_any_signature_header = timestamp.is_some() || nonce.is_some() || signature.is_some();
    let encrypt_key = encrypt_key.filter(|value| !value.is_empty());

    if encrypted || (has_any_signature_header && encrypt_key.is_some()) {
        let (Some(timestamp), Some(nonce), Some(signature), Some(encrypt_key)) =
            (timestamp, nonce, signature, encrypt_key)
        else {
            return false;
        };

        let mut digest = Sha256::new();
        digest.update(timestamp.as_bytes());
        digest.update(nonce.as_bytes());
        digest.update(encrypt_key.as_bytes());
        digest.update(body);
        let expected = hex::encode(digest.finalize());
        return lark_signed_webhook_digest_eq(&expected, signature);
    }

    // Partial signature headers are never a valid plaintext authentication
    // mode. A complete absence of signature headers is the documented
    // verification-token path for plaintext event subscriptions and URL
    // verification challenges.
    if has_any_signature_header {
        return false;
    }

    verify_challenge_token(
        payload
            .pointer("/header/token")
            .or_else(|| payload.get("token")),
        verification_token,
    )
}

fn decrypt_lark_webhook_body(body: &[u8], encrypt_key: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let envelope: serde_json::Value = serde_json::from_slice(body)
        .map_err(|error| anyhow::Error::msg(format!("invalid webhook JSON payload: {error}")))?;
    let Some(encrypted) = envelope
        .get("encrypt")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Ok(body.to_vec());
    };

    let encrypt_key = encrypt_key
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::Error::msg("encrypted webhook requires encrypt_key"))?;
    let encrypted = base64::engine::general_purpose::STANDARD
        .decode(encrypted)
        .map_err(|error| {
            anyhow::Error::msg(format!("invalid encrypted webhook payload: {error}"))
        })?;
    if encrypted.len() < 32 || (encrypted.len() - 16) % 16 != 0 {
        anyhow::bail!("invalid encrypted webhook payload length");
    }

    let key = Sha256::digest(encrypt_key.as_bytes());
    let iv = &encrypted[..16];
    let mut ciphertext = encrypted[16..].to_vec();
    let plaintext = cbc::Decryptor::<Aes256>::new_from_slices(&key, iv)
        .map_err(|error| anyhow::Error::msg(format!("invalid webhook key or IV: {error}")))?
        .decrypt_padded::<Pkcs7>(&mut ciphertext)
        .map_err(|error| {
            anyhow::Error::msg(format!("failed to decrypt webhook payload: {error}"))
        })?;
    Ok(plaintext.to_vec())
}

async fn handle_lark_http_event(
    axum::extract::State(state): axum::extract::State<LarkHttpAppState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let raw_payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": error.to_string()})),
                "Lark webhook: invalid or undecryptable payload"
            );
            return (StatusCode::BAD_REQUEST, "invalid webhook payload").into_response();
        }
    };
    let encrypted = lark_webhook_is_encrypted(&raw_payload);
    if encrypted
        && !verify_lark_webhook_request(
            &state.verification_token,
            state.channel.encrypt_key.as_deref(),
            &headers,
            &body,
            &raw_payload,
        )
    {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "Lark webhook: invalid authentication"
        );
        return (StatusCode::UNAUTHORIZED, "invalid authentication").into_response();
    }

    let decrypted_body =
        match decrypt_lark_webhook_body(&body, state.channel.encrypt_key.as_deref()) {
            Ok(body) => body,
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": error.to_string()})),
                    "Lark webhook: invalid or undecryptable payload"
                );
                return (StatusCode::BAD_REQUEST, "invalid webhook payload").into_response();
            }
        };

    let payload: serde_json::Value = match serde_json::from_slice(&decrypted_body) {
        Ok(payload) => payload,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": error.to_string()})),
                "Lark webhook: invalid decrypted JSON payload"
            );
            return (StatusCode::BAD_REQUEST, "invalid JSON payload").into_response();
        }
    };

    let authenticated = encrypted
        || verify_lark_webhook_request(
            &state.verification_token,
            state.channel.encrypt_key.as_deref(),
            &headers,
            &body,
            &payload,
        );

    if let Some(challenge_value) = payload.get("challenge") {
        let Some(challenge) = challenge_value.as_str() else {
            return (StatusCode::FORBIDDEN, "invalid challenge").into_response();
        };
        if !authenticated {
            return (StatusCode::FORBIDDEN, "invalid token").into_response();
        }

        let resp = serde_json::json!({ "challenge": challenge });
        return (StatusCode::OK, axum::Json(resp)).into_response();
    }

    if !authenticated {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "Lark webhook: invalid authentication"
        );
        return (StatusCode::UNAUTHORIZED, "invalid authentication").into_response();
    }

    // Card button click events are not message events — route them
    // through the approval-card resolver and short-circuit before the
    // generic message parser sees them.
    let event_type = payload
        .pointer("/header/event_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if state
        .channel
        .handle_card_action_ingress(event_type, payload.get("event"))
        .await
    {
        return (StatusCode::OK, "ok").into_response();
    }

    if event_type != "im.message.receive_v1" {
        return (StatusCode::OK, "ok").into_response();
    }

    let Some(pending) = state.channel.parse_pending_event_message(&payload) else {
        return (StatusCode::OK, "ok").into_response();
    };
    let pending_message_id = pending.message_id.clone();
    let pending_reply_target = pending.chat_id.clone();

    if !state
        .channel
        .claim_seen_message_id(&pending_message_id)
        .await
    {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"message_id": pending_message_id})),
            "Lark webhook: duplicate message ignored"
        );
        return (StatusCode::OK, "ok").into_response();
    }

    let outbound_tx = state.outbound_tx.clone();
    let permit = match outbound_tx.try_reserve() {
        Ok(permit) => permit,
        Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {
            state
                .channel
                .release_seen_message_id(&pending_message_id)
                .await;
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "message_id": pending_message_id,
                        "error_key": "lark.webhook.outbound_queue_full",
                    })),
                "Lark webhook: outbound queue full; rejecting for retry"
            );
            return (StatusCode::SERVICE_UNAVAILABLE, "outbound queue full").into_response();
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => {
            state
                .channel
                .release_seen_message_id(&pending_message_id)
                .await;
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "message_id": pending_message_id,
                        "error_key": "lark.webhook.worker_stopped",
                    })),
                "Lark webhook: outbound worker stopped; rejecting for retry"
            );
            return (StatusCode::SERVICE_UNAVAILABLE, "listener stopping").into_response();
        }
    };

    // Record the fast-ack before releasing the reserved queue slot so the
    // worker cannot deliver the message before its ack bookkeeping exists.
    if let Some(ack_emoji) = state.channel.ack_emoji() {
        let reaction_channel = Arc::clone(&state.channel);
        let reaction_message_id = pending_message_id.clone();
        let reaction_reply_target = pending_reply_target;
        let fast_ack_emoji = ack_emoji.clone();
        let fast_ack_handle = zeroclaw_spawn::spawn!(async move {
            if let Err(e) = <LarkChannel as Channel>::add_reaction(
                &reaction_channel,
                &reaction_reply_target,
                &reaction_message_id,
                &fast_ack_emoji,
            )
            .await
            {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "message_id": reaction_message_id,
                            "error": format!("{e}"),
                            "error_key": "lark.inbound_fast_ack.failed",
                        })),
                    "Lark inbound fast-ack failed (soft, webhook path)"
                );
            }
        });
        state
            .channel
            .record_inbound_ack_emoji(&pending_message_id, &ack_emoji, fast_ack_handle);
    }
    permit.send(pending);

    (StatusCode::OK, "ok").into_response()
}

fn build_lark_http_router(state: LarkHttpAppState) -> axum::Router {
    axum::Router::new()
        .route("/lark", axum::routing::post(handle_lark_http_event))
        .with_state(state)
}

impl LarkChannel {
    pub fn new(
        app_id: String,
        app_secret: String,
        verification_token: String,
        port: Option<u16>,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        mention_only: bool,
    ) -> Self {
        Self::new_with_platform(
            app_id,
            app_secret,
            verification_token,
            port,
            alias,
            peer_resolver,
            mention_only,
            LarkPlatform::Lark,
        )
    }

    /// Return the alias under `[channels.lark.<alias>]` that this
    /// channel handle is bound to.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    fn new_with_platform(
        app_id: String,
        app_secret: String,
        verification_token: String,
        port: Option<u16>,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        mention_only: bool,
        platform: LarkPlatform,
    ) -> Self {
        Self {
            app_id,
            app_secret,
            encrypt_key: None,
            verification_token,
            port,
            alias: alias.into(),
            peer_resolver,
            resolved_bot_open_id: Arc::new(StdRwLock::new(None)),
            mention_only,
            platform,
            receive_mode: zeroclaw_config::schema::LarkReceiveMode::default(),
            tenant_token: Arc::new(RwLock::new(None)),
            seen_message_ids: Arc::new(RwLock::new(HashMap::new())),
            proxy_url: None,
            workspace_dir: None,
            transcription: None,
            transcription_manager: None,
            pending_approvals: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            approval_timeout_secs: 120,
            per_user_session: false,
            ack_reactions: true,
            ack_emoji_resolver: Arc::new(|| "\u{1F440}".to_string()),
            reaction_ids: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            inbound_ack_emojis: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            stream_mode: StreamMode::Off,
            draft_update_interval_ms: 1000,
            attachment_limits_resolver: Arc::new(LarkAttachmentLimits::default),
            last_draft_edit: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            #[cfg(test)]
            api_base_override: None,
            #[cfg(test)]
            attachment_download_timeout_override: None,
        }
    }

    /// Build from `LarkConfig` using legacy compatibility:
    /// when `use_feishu=true`, this instance routes to Feishu endpoints.
    pub fn from_config(
        config: &zeroclaw_config::schema::LarkConfig,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        let platform = if config.use_feishu {
            LarkPlatform::Feishu
        } else {
            LarkPlatform::Lark
        };
        let mut ch = Self::new_with_platform(
            config.app_id.clone(),
            config.app_secret.clone(),
            config.verification_token.clone().unwrap_or_default(),
            config.port,
            alias,
            peer_resolver,
            config.mention_only,
            platform,
        );
        ch.encrypt_key = config.encrypt_key.clone();
        ch.receive_mode = config.receive_mode.clone();
        ch.proxy_url = config.proxy_url.clone();
        ch
    }

    /// Install a resolver that reads the channel's inbound attachment byte
    /// limits from canonical live config on every download.
    pub fn with_attachment_limits_resolver(
        mut self,
        resolver: Arc<dyn Fn() -> LarkAttachmentLimits + Send + Sync>,
    ) -> Self {
        self.attachment_limits_resolver = resolver;
        self
    }

    /// Resolve the current inbound attachment byte limits for this channel.
    pub fn attachment_limits(&self) -> LarkAttachmentLimits {
        (self.attachment_limits_resolver)()
    }

    fn attachment_download_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.attachment_download_timeout_override {
            return timeout;
        }
        LARK_ATTACHMENT_DOWNLOAD_TIMEOUT
    }

    /// Override the default approval timeout (300s) — set by the
    /// orchestrator from `[channels.lark.<alias>].approval_timeout_secs`.
    pub fn with_approval_timeout_secs(mut self, secs: u64) -> Self {
        self.approval_timeout_secs = secs;
        self
    }

    /// Configure whether group-chat sessions key on the sender's `open_id`
    /// (per-user isolation) or on `chat_id` (shared session). No effect on
    /// 1-on-1 chats (where `chat_id` is already unique per user-bot pair).
    /// Set by the orchestrator from `[channels.lark.<alias>].per_user_session`.
    pub fn with_per_user_session(mut self, enabled: bool) -> Self {
        self.per_user_session = enabled;
        self
    }

    pub fn with_ack_reactions(mut self, enabled: bool) -> Self {
        self.ack_reactions = enabled;
        self
    }

    /// Supply the resolver for the inbound fast-ack emoji. The orchestrator
    /// passes a closure that reads the canonical live config for this
    /// instance's alias, so a published change reaches the next message
    /// without rebuilding the channel.
    pub fn with_ack_emoji_resolver(
        mut self,
        resolver: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        self.ack_emoji_resolver = resolver;
        self
    }

    /// The in-progress acknowledgement emoji to post for the current inbound
    /// message, resolved from live config. `None` when the fast-ack is disabled
    /// (`[channels].ack_reactions = false` or the per-alias override) or the
    /// resolved emoji is empty.
    fn ack_emoji(&self) -> Option<String> {
        let emoji = (self.ack_emoji_resolver)();
        (self.ack_reactions && !emoji.is_empty()).then_some(emoji)
    }

    /// Record the in-progress acknowledgement emoji this instance is about to
    /// post for `message_id`, together with the task that posts it. The
    /// orchestrator takes this back before withdrawing the acknowledgement, so
    /// it removes exactly the emoji the channel added and can wait for that add
    /// to finish during cleanup. The record stays until it is taken, however
    /// long the message waits in a queue; entries for messages the orchestrator
    /// never handles are bounded by count ([`INBOUND_ACK_CAPACITY`]), not age.
    fn record_inbound_ack_emoji(
        &self,
        message_id: &str,
        emoji: &str,
        handle: tokio::task::JoinHandle<()>,
    ) {
        let now = Instant::now();
        let mut map = self
            .inbound_ack_emojis
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() >= INBOUND_ACK_CAPACITY
            && !map.contains_key(message_id)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, _, recorded))| *recorded)
                .map(|(id, _)| id.clone())
        {
            map.remove(&oldest);
        }
        map.insert(message_id.to_string(), (emoji.to_string(), handle, now));
    }

    /// Take back the in-progress acknowledgement recorded for `message_id`
    /// without waiting for the channel's own add: the reply path must never
    /// block on a stalled reaction endpoint. The returned [`InboundAck`] carries
    /// the emoji the channel actually posted and the task that posts it, so the
    /// caller can wait for that add during cleanup, before withdrawing. `None`
    /// when the channel did not fast-ack this message.
    fn take_inbound_ack(&self, message_id: &str) -> Option<InboundAck> {
        let entry = self
            .inbound_ack_emojis
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(message_id);
        let (emoji, handle, _) = entry?;
        Some(InboundAck {
            emoji,
            completion: Some(handle),
        })
    }

    /// Configure the workspace root used to validate local outbound media
    /// marker targets before upload.
    pub fn with_workspace_dir(mut self, dir: PathBuf) -> Self {
        self.workspace_dir = Some(dir);
        self
    }

    pub fn with_streaming(
        mut self,
        stream_mode: StreamMode,
        draft_update_interval_ms: u64,
    ) -> Self {
        let effective_stream_mode = match stream_mode {
            StreamMode::MultiMessage => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note,),
                    "lark: stream_mode=multi_message is not supported by Feishu's editable-card surface; falling back to off (no draft streaming). Use stream_mode=partial for incremental card edits."
                );
                StreamMode::Off
            }
            other => other,
        };
        self.stream_mode = effective_stream_mode;
        self.draft_update_interval_ms = draft_update_interval_ms;
        self
    }

    fn resolve_sender<'a>(&self, chat_id: &'a str, sender_open_id: Option<&'a str>) -> &'a str {
        if self.per_user_session {
            match sender_open_id {
                Some(oid) if !oid.is_empty() => oid,
                _ => chat_id,
            }
        } else {
            chat_id
        }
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

    fn http_client(&self) -> reqwest::Client {
        zeroclaw_config::schema::build_channel_proxy_client(
            self.platform.proxy_service_key(),
            self.proxy_url.as_deref(),
        )
    }

    fn channel_name(&self) -> &'static str {
        self.platform.channel_name()
    }

    fn api_base(&self) -> &str {
        #[cfg(test)]
        if let Some(ref url) = self.api_base_override {
            return url.as_str();
        }
        self.platform.api_base()
    }

    fn ws_base(&self) -> &'static str {
        self.platform.ws_base()
    }

    fn ws_endpoint_url(&self) -> String {
        #[cfg(test)]
        if let Some(ref url) = self.api_base_override {
            return format!("{url}/callback/ws/endpoint");
        }
        format!("{}/callback/ws/endpoint", self.ws_base())
    }

    fn tenant_access_token_url(&self) -> String {
        format!("{}/auth/v3/tenant_access_token/internal", self.api_base())
    }

    fn bot_info_url(&self) -> String {
        format!("{}/bot/v3/info", self.api_base())
    }

    fn send_message_url(&self, receive_id: &str) -> String {
        format!(
            "{}/im/v1/messages?receive_id_type={}",
            self.api_base(),
            lark_receive_id_type_for(receive_id)
        )
    }

    /// PATCH endpoint for updating the content of a previously-sent message
    /// (used to flip an approval card from its interactive state to its
    /// resolved/banner state after the user clicks a button).
    fn patch_message_url(&self, message_id: &str) -> String {
        format!("{}/im/v1/messages/{message_id}", self.api_base())
    }

    fn message_reaction_url(&self, message_id: &str) -> String {
        format!("{}/im/v1/messages/{message_id}/reactions", self.api_base())
    }

    fn delete_message_reaction_url(&self, message_id: &str, reaction_id: &str) -> String {
        format!(
            "{}/im/v1/messages/{message_id}/reactions/{reaction_id}",
            self.api_base()
        )
    }

    fn image_resource_url(&self, message_id: &str, image_key: &str) -> String {
        format!(
            "{}/im/v1/messages/{message_id}/resources/{image_key}?type=image",
            self.api_base()
        )
    }

    fn file_download_url(&self, message_id: &str, file_key: &str) -> String {
        format!(
            "{}/im/v1/messages/{message_id}/resources/{file_key}?type=file",
            self.api_base()
        )
    }

    fn resolved_bot_open_id(&self) -> Option<String> {
        self.resolved_bot_open_id
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn set_resolved_bot_open_id(&self, open_id: Option<String>) {
        if let Ok(mut guard) = self.resolved_bot_open_id.write() {
            *guard = open_id;
        }
    }

    async fn post_message_reaction_with_token(
        &self,
        message_id: &str,
        token: &str,
        emoji_type: &str,
    ) -> anyhow::Result<reqwest::Response> {
        let url = self.message_reaction_url(message_id);
        let body = serde_json::json!({
            "reaction_type": {
                "emoji_type": emoji_type
            }
        });

        let response = self
            .http_client()
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .json(&body)
            .send()
            .await?;

        Ok(response)
    }

    /// POST /callback/ws/endpoint → (wss_url, client_config)
    async fn get_ws_endpoint(&self) -> anyhow::Result<(String, WsClientConfig)> {
        let resp = self
            .http_client()
            .post(self.ws_endpoint_url())
            .header("locale", self.platform.locale_header())
            .json(&serde_json::json!({
                "AppID": self.app_id,
                "AppSecret": self.app_secret,
            }))
            .send()
            .await?
            .json::<WsEndpointResp>()
            .await?;
        if resp.code != 0 {
            anyhow::bail!(
                "WS endpoint failed: code={} msg={}",
                resp.code,
                resp.msg.as_deref().unwrap_or("(none)")
            );
        }
        let ep = resp.data.ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "WS endpoint: empty data"
            );
            anyhow::Error::msg("WS endpoint: empty data")
        })?;
        Ok((ep.url, ep.client_config.unwrap_or_default()))
    }

    /// WS long-connection event loop.  Returns Ok(()) when the connection closes
    /// (the caller reconnects).
    async fn listen_ws(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        self.ensure_bot_open_id().await;
        let (wss_url, client_config) = self.get_ws_endpoint().await?;
        let service_id = wss_url
            .split('?')
            .nth(1)
            .and_then(|qs| {
                qs.split('&')
                    .find(|kv| kv.starts_with("service_id="))
                    .and_then(|kv| kv.split('=').nth(1))
                    .and_then(|v| v.parse::<i32>().ok())
            })
            .unwrap_or(0);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"wss_url": wss_url})),
            "connecting to"
        );

        let (ws_stream, _) = zeroclaw_config::schema::ws_connect_with_proxy(
            &wss_url,
            "channel.lark",
            self.proxy_url.as_deref(),
        )
        .await?;
        let (mut write, mut read) = ws_stream.split();
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"service_id": service_id})),
            "WS connected (service_id=)"
        );

        let mut ping_secs = client_config.ping_interval.unwrap_or(120).max(10);
        let mut hb_interval = tokio::time::interval(Duration::from_secs(ping_secs));
        let mut timeout_check = tokio::time::interval(Duration::from_secs(10));
        hb_interval.tick().await; // consume immediate tick

        let mut seq: u64 = 0;
        let mut last_recv = Instant::now();

        // Send initial ping immediately (like the official SDK) so the server
        // starts responding with pongs and we can calibrate the ping_interval.
        seq = seq.wrapping_add(1);
        let initial_ping = PbFrame {
            seq_id: seq,
            log_id: 0,
            service: service_id,
            method: 0,
            headers: vec![PbHeader {
                key: "type".into(),
                value: "ping".into(),
            }],
            payload: None,
        };
        if write
            .send(WsMsg::Binary(initial_ping.encode_to_vec().into()))
            .await
            .is_err()
        {
            anyhow::bail!("initial ping failed");
        }
        let mut frag_cache: HashMap<String, FragEntry> = HashMap::new();
        let (outbound_tx, outbound_rx) =
            tokio::sync::mpsc::channel::<PendingInboundMessage>(LARK_INBOUND_QUEUE_CAPACITY);
        let mut outbound_worker = Box::pin(run_inbound_worker(self.clone(), outbound_rx, tx));
        let mut worker_exited = false;

        loop {
            tokio::select! {
                biased;

                _ = hb_interval.tick() => {
                    seq = seq.wrapping_add(1);
                    let ping = PbFrame {
                        seq_id: seq, log_id: 0, service: service_id, method: 0,
                        headers: vec![PbHeader { key: "type".into(), value: "ping".into() }],
                        payload: None,
                    };
                    if write.send(WsMsg::Binary(ping.encode_to_vec().into())).await.is_err() {
                        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown), "ping failed, reconnecting");
                        break;
                    }
                    // GC stale fragments > 5 min
                    let cutoff = Instant::now().checked_sub(Duration::from_secs(300)).unwrap_or(Instant::now());
                    frag_cache.retain(|_, (_, ts)| *ts > cutoff);
                }

                _ = timeout_check.tick() => {
                    if last_recv.elapsed() > WS_HEARTBEAT_TIMEOUT {
                        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown), "heartbeat timeout, reconnecting");
                        break;
                    }
                }

                _ = outbound_worker.as_mut() => {
                    worker_exited = true;
                    break;
                }

                msg = read.next() => {
                    let raw = match msg {
                        Some(Ok(ws_msg)) => {
                            if should_refresh_last_recv(&ws_msg) {
                                last_recv = Instant::now();
                            }
                            match ws_msg {
                                WsMsg::Binary(b) => b,
                                WsMsg::Ping(d) => { let _ = write.send(WsMsg::Pong(d)).await; continue; }
                                WsMsg::Close(_) => { ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "WS closed — reconnecting"); break; }
                                _ => continue,
                            }
                        }
                        None => { ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "WS closed — reconnecting"); break; }
                        Some(Err(e)) => { ::zeroclaw_log::record!(ERROR, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_outcome(::zeroclaw_log::EventOutcome::Failure).with_attrs(::serde_json::json!({"error": format!("{}", e)})), "WS read error"); break; }
                    };

                    let frame = match PbFrame::decode(&raw[..]) {
                        Ok(f) => f,
                        Err(e) => { ::zeroclaw_log::record!(ERROR, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_outcome(::zeroclaw_log::EventOutcome::Failure).with_attrs(::serde_json::json!({"error": format!("{}", e)})), "proto decode"); continue; }
                    };

                    // CONTROL frame
                    if frame.method == 0 {
                        if frame.header_value("type") == "pong"
                            && let Some(p) = &frame.payload
                                && let Ok(cfg) = serde_json::from_slice::<WsClientConfig>(p)
                                    && let Some(secs) = cfg.ping_interval {
                                        let secs = secs.max(10);
                                        if secs != ping_secs {
                                            ping_secs = secs;
                                            hb_interval = tokio::time::interval(Duration::from_secs(ping_secs));
                                            ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"ping_secs": ping_secs})), "ping_interval → s");
                                        }
                                    }
                        continue;
                    }

                    // DATA frame
                    let msg_type = frame.header_value("type").to_string();
                    let msg_id = frame.header_value("message_id").to_string();
                    let sum = frame.header_value("sum");
                    let seq_num = frame.header_value("seq").parse::<usize>().unwrap_or(0);

                    // Reassemble before ACK so the final frame of an accepted
                    // event can be withheld when the outbound queue is full.
                    // Incomplete fragments are acknowledged immediately.
                    let Some(payload) = reassemble_lark_ws_frame(
                        &mut frag_cache, &msg_id, sum, seq_num, frame.payload.as_deref(),
                    ) else {
                        send_lark_ws_ack(&mut write, &frame).await;
                        continue;
                    };

                    if msg_type != "event" {
                        send_lark_ws_ack(&mut write, &frame).await;
                        continue;
                    }

                    let event: LarkEvent = match serde_json::from_slice(&payload) {
                        Ok(e) => e,
                        Err(e) => {
                            ::zeroclaw_log::record!(ERROR, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_outcome(::zeroclaw_log::EventOutcome::Failure).with_attrs(::serde_json::json!({"error": format!("{}", e)})), "event JSON");
                            send_lark_ws_ack(&mut write, &frame).await;
                            continue;
                        }
                    };
                    if event.header.event_type != "im.message.receive_v1" {
                        send_lark_ws_ack(&mut write, &frame).await;
                        let _ = self
                            .handle_card_action_ingress(
                                &event.header.event_type,
                                Some(&event.event),
                            )
                            .await;
                        continue;
                    }

                    let event_payload = event.event;

                    let recv: MsgReceivePayload = match serde_json::from_value(event_payload.clone()) {
                        Ok(r) => r,
                        Err(e) => {
                            ::zeroclaw_log::record!(ERROR, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail).with_outcome(::zeroclaw_log::EventOutcome::Failure).with_attrs(::serde_json::json!({"error": format!("{}", e)})), "payload parse");
                            send_lark_ws_ack(&mut write, &frame).await;
                            continue;
                        }
                    };

                    if recv.sender.sender_type == "app" || recv.sender.sender_type == "bot" {
                        send_lark_ws_ack(&mut write, &frame).await;
                        continue;
                    }

                    let sender_open_id = recv.sender.sender_id.open_id.as_deref().unwrap_or("");
                    if !self.is_user_allowed(sender_open_id) {
                        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"sender_open_id": sender_open_id})), "WS: ignoring (not in peer group)");
                        send_lark_ws_ack(&mut write, &frame).await;
                        continue;
                    }

                    let lark_msg = &recv.message;

                    // Dedup; remove the id again if the queue cannot accept the
                    // event so a later Feishu retry can be processed.
                    if !self.claim_seen_message_id(&lark_msg.message_id).await {
                        ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), &format!("WS: dup {}", lark_msg.message_id));
                        send_lark_ws_ack(&mut write, &frame).await;
                        continue;
                    }

                    // Decode content synchronously; all network work happens on
                    // the outbound worker so this loop keeps reading, acking,
                    // and heartbeating.
                    let (pending_payload, group_gate_checked) = match lark_msg.message_type.as_str() {
                        "post" => match self.parse_gated_post_content(
                            &lark_msg.content,
                            &lark_msg.chat_type,
                            &lark_msg.mentions,
                        ) {
                            Some(parsed) => (
                                PendingInboundPayload::Post {
                                    text: parsed.text,
                                    attachments: parsed.attachments,
                                },
                                true,
                            ),
                            None => {
                                send_lark_ws_ack(&mut write, &frame).await;
                                continue;
                            }
                        },
                        "text" => {
                            let text = match serde_json::from_str::<serde_json::Value>(&lark_msg.content) {
                                Ok(v) => match v
                                    .get("text")
                                    .and_then(|t| t.as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    Some(t) => resolve_lark_mention_placeholders(t, &lark_msg.mentions),
                                    None => {
                                        send_lark_ws_ack(&mut write, &frame).await;
                                        continue;
                                    }
                                },
                                Err(_) => {
                                    send_lark_ws_ack(&mut write, &frame).await;
                                    continue;
                                }
                            };
                            (PendingInboundPayload::Ready(text), false)
                        }
                        "image" => {
                            let image_key = match serde_json::from_str::<serde_json::Value>(&lark_msg.content) {
                                Ok(v) => match v.get("image_key").and_then(|k| k.as_str()) {
                                    Some(k) => k.to_string(),
                                    None => {
                                        ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "WS: image message missing image_key");
                                        send_lark_ws_ack(&mut write, &frame).await;
                                        continue;
                                    }
                                },
                                Err(_) => {
                                    send_lark_ws_ack(&mut write, &frame).await;
                                    continue;
                                }
                            };
                            (PendingInboundPayload::Image { image_key }, false)
                        }
                        "file" => {
                            let v: serde_json::Value = match serde_json::from_str(&lark_msg.content) {
                                Ok(v) => v,
                                Err(_) => {
                                    send_lark_ws_ack(&mut write, &frame).await;
                                    continue;
                                }
                            };
                            let file_key = match v.get("file_key").and_then(|k| k.as_str()) {
                                Some(k) => k.to_string(),
                                None => {
                                    ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "WS: file message missing file_key");
                                    send_lark_ws_ack(&mut write, &frame).await;
                                    continue;
                                }
                            };
                            let file_name = v
                                .get("file_name")
                                .and_then(|n| n.as_str())
                                .unwrap_or("unknown_file")
                                .to_string();
                            (PendingInboundPayload::File { file_key, file_name }, false)
                        }
                        "audio" => {
                            let Some(manager) = self.transcription_manager.as_ref() else {
                                ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), &format!("WS: audio message in {} (transcription not configured)", lark_msg.chat_id));
                                send_lark_ws_ack(&mut write, &frame).await;
                                continue;
                            };
                            (
                                PendingInboundPayload::Audio {
                                    content: lark_msg.content.clone(),
                                    manager: Arc::clone(manager),
                                },
                                false,
                            )
                        }
                        "list" => match parse_list_content(&lark_msg.content) {
                            Some(t) => (PendingInboundPayload::Ready(t), false),
                            None => {
                                ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), "WS: list message with no extractable text");
                                send_lark_ws_ack(&mut write, &frame).await;
                                continue;
                            }
                        },
                        _ => {
                            ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note), &format!("WS: skipping unsupported type '{}'", lark_msg.message_type));
                            send_lark_ws_ack(&mut write, &frame).await;
                            continue;
                        }
                    };

                    // Group-chat: only respond when explicitly @-mentioned.
                    // Post mentions were already checked above.
                    if !group_gate_checked
                        && lark_msg.chat_type == "group"
                        && !should_respond_in_group(
                            self.mention_only,
                            self.resolved_bot_open_id().as_deref(),
                            &lark_msg.mentions,
                            &[],
                        )
                    {
                        send_lark_ws_ack(&mut write, &frame).await;
                        continue;
                    }

                    let pending = PendingInboundMessage {
                        message_id: lark_msg.message_id.clone(),
                        chat_id: lark_msg.chat_id.clone(),
                        sender_open_id: sender_open_id.to_string(),
                        timestamp: current_unix_timestamp_secs(),
                        payload: pending_payload,
                    };
                    match outbound_tx.try_send(pending) {
                        Ok(()) => {
                            // Acknowledge only after the worker queue accepts the
                            // event so a full queue leaves it unacked for Feishu
                            // to retry instead of dropping it.
                            send_lark_ws_ack(&mut write, &frame).await;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            self.release_seen_message_id(&lark_msg.message_id).await;
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({
                                        "message_id": lark_msg.message_id,
                                        "error_key": "lark.ws.outbound_queue_full",
                                    })),
                                "WS: outbound queue full; withholding ack for retry"
                            );
                            continue;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                    }

                    if let Some(ack_emoji) = self.ack_emoji() {
                        let reaction_channel = self.clone();
                        let reaction_message_id = lark_msg.message_id.clone();
                        let reaction_reply_target = lark_msg.chat_id.clone();
                        let fast_ack_emoji = ack_emoji.clone();
                        let fast_ack_handle = zeroclaw_spawn::spawn!(async move {
                            if let Err(e) = <LarkChannel as Channel>::add_reaction(
                                &reaction_channel,
                                &reaction_reply_target,
                                &reaction_message_id,
                                &fast_ack_emoji,
                            )
                            .await
                        {
                            ::zeroclaw_log::record!(
                                DEBUG,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note,
                                )
                                .with_attrs(::serde_json::json!({
                                    "message_id": reaction_message_id,
                                    "error": format!("{e}"),
                                    "error_key": "lark.inbound_fast_ack.failed",
                                })),
                                "Lark inbound fast-ack failed (soft)"
                            );
                        }
                    });
                        self.record_inbound_ack_emoji(
                            &lark_msg.message_id,
                            &ack_emoji,
                            fast_ack_handle,
                        );
                    } // if let Some(ack_emoji) = self.ack_emoji()
                }
            }
        }
        // Close the queue and finish accepted work before returning for a
        // reconnect. Dropping the worker here would lose already-acknowledged
        // messages that the orchestrator can never recover.
        drop(outbound_tx);
        if !worker_exited {
            let _ = outbound_worker.await;
        }
        Ok(())
    }

    /// Check if a user open_id is allowed
    fn is_user_allowed(&self, open_id: &str) -> bool {
        let peers = (self.peer_resolver)();
        crate::allowlist::is_user_allowed(&peers, open_id, crate::allowlist::Match::Sensitive)
    }

    async fn claim_seen_message_id(&self, message_id: &str) -> bool {
        if message_id.is_empty() {
            return true;
        }
        let now = Instant::now();
        let mut seen = self.seen_message_ids.write().await;
        seen.retain(|_, seen_at| now.duration_since(*seen_at) < Duration::from_secs(30 * 60));
        if seen.contains_key(message_id) {
            return false;
        }
        seen.insert(message_id.to_string(), now);
        true
    }

    async fn release_seen_message_id(&self, message_id: &str) {
        if !message_id.is_empty() {
            self.seen_message_ids.write().await.remove(message_id);
        }
    }

    /// Get or refresh tenant access token
    async fn get_tenant_access_token(&self) -> anyhow::Result<String> {
        // Check cache first
        {
            let cached = self.tenant_token.read().await;
            if let Some(ref token) = *cached
                && Instant::now() < token.refresh_after
            {
                return Ok(token.value.clone());
            }
        }

        let url = self.tenant_access_token_url();
        let body = serde_json::json!({
            "app_id": self.app_id,
            "app_secret": self.app_secret,
        });

        let resp = self.http_client().post(&url).json(&body).send().await?;
        let status = resp.status();
        let data: serde_json::Value = resp.json().await?;

        if !status.is_success() {
            anyhow::bail!("tenant_access_token request failed: status={status}, body={data}");
        }

        let code = data.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = data
                .get("msg")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error");
            anyhow::bail!("tenant_access_token failed: {msg}");
        }

        let token = data
            .get("tenant_access_token")
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "missing tenant_access_token in response"
                );
                anyhow::Error::msg("missing tenant_access_token in response")
            })?
            .to_string();

        let ttl_seconds = extract_lark_token_ttl_seconds(&data);
        let refresh_after = next_token_refresh_deadline(Instant::now(), ttl_seconds);

        // Cache it with proactive refresh metadata.
        {
            let mut cached = self.tenant_token.write().await;
            *cached = Some(CachedTenantToken {
                value: token.clone(),
                refresh_after,
            });
        }

        Ok(token)
    }

    /// Invalidate cached token (called when API reports an expired tenant token).
    async fn invalidate_token(&self) {
        let mut cached = self.tenant_token.write().await;
        *cached = None;
    }

    /// Best-effort persistence of inbound attachment bytes to `{workspace_dir}/lark_files/`.
    async fn persist_inbound_file(
        &self,
        message_id: &str,
        resource_key: &str,
        file_name: &str,
        data: &[u8],
    ) -> Option<(PathBuf, String)> {
        let workspace_dir = self.workspace_dir.as_deref()?;
        match save_inbound_lark_bytes(workspace_dir, message_id, resource_key, file_name, data)
            .await
        {
            Ok(saved) => Some(saved),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Save)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "error": zeroclaw_runtime::security::scrub(&e.to_string()),
                            "resource_key": resource_key,
                        })),
                    "failed to persist inbound Lark attachment to workspace"
                );
                None
            }
        }
    }

    /// Parse a post and apply the group mention gate before any network work.
    fn parse_gated_post_content(
        &self,
        content: &str,
        chat_type: &str,
        mentions: &[serde_json::Value],
    ) -> Option<ParsedPostContent> {
        let parsed = parse_post_content_details(content)?;
        let bot_open_id = self.resolved_bot_open_id();
        if chat_type == "group"
            && !should_respond_in_group(
                self.mention_only,
                bot_open_id.as_deref(),
                mentions,
                &parsed.mentioned_open_ids,
            )
        {
            return None;
        }
        Some(parsed)
    }

    /// Parse a post, apply the group mention gate before any network work, then
    /// download embedded attachments and append their markers to the caption.
    async fn prepare_post_content(
        &self,
        message_id: &str,
        content: &str,
        chat_type: &str,
        mentions: &[serde_json::Value],
    ) -> Option<(String, Vec<String>)> {
        let ParsedPostContent {
            text,
            mentioned_open_ids,
            attachments,
        } = self.parse_gated_post_content(content, chat_type, mentions)?;
        let text = self
            .resolve_post_content(message_id, text, attachments)
            .await;
        Some((text, mentioned_open_ids))
    }

    fn build_inbound_channel_message(
        &self,
        message_id: &str,
        chat_id: &str,
        sender_open_id: &str,
        content: String,
        timestamp: u64,
    ) -> ChannelMessage {
        ChannelMessage {
            id: message_id.to_string(),
            sender: self
                .resolve_sender(chat_id, Some(sender_open_id))
                .to_string(),
            reply_target: chat_id.to_string(),
            content,
            channel: self.channel_name().to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp,
            thread_ts: None,
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,
            ..Default::default()
        }
    }

    /// Download an image, returning the same fallback marker as standalone
    /// image messages when the download fails or exceeds its deadline.
    async fn resolve_image_marker(&self, message_id: &str, image_key: &str) -> String {
        let timeout = self.attachment_download_timeout();
        match tokio::time::timeout(
            timeout,
            self.download_image_as_marker(message_id, image_key),
        )
        .await
        {
            Ok(Some(marker)) => marker,
            Ok(None) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"image_key": image_key})),
                    "failed to download image"
                );
                format!("[IMAGE:{image_key} | download failed]")
            }
            Err(_) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "image_key": image_key,
                            "timeout_secs": timeout.as_secs_f64(),
                        })),
                    "image download timed out"
                );
                format!("[IMAGE:{image_key} | download failed]")
            }
        }
    }

    /// Download a file, returning the same fallback marker as standalone
    /// file messages when the download fails or exceeds its deadline.
    async fn resolve_file_content(
        &self,
        message_id: &str,
        file_key: &str,
        file_name: &str,
    ) -> String {
        let timeout = self.attachment_download_timeout();
        match tokio::time::timeout(
            timeout,
            self.download_file_as_content(message_id, file_key, file_name),
        )
        .await
        {
            Ok(Some(content)) => content,
            Ok(None) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"file_key": file_key})),
                    "failed to download file"
                );
                format!("[ATTACHMENT:{file_name} | download failed]")
            }
            Err(_) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "file_key": file_key,
                            "timeout_secs": timeout.as_secs_f64(),
                        })),
                    "file download timed out"
                );
                format!("[ATTACHMENT:{file_name} | download failed]")
            }
        }
    }

    /// Download any embedded image/file elements and append the same markers
    /// used by standalone image/file messages to the caption text.
    async fn resolve_post_content(
        &self,
        message_id: &str,
        mut text: String,
        attachments: Vec<PostAttachment>,
    ) -> String {
        for attachment in attachments {
            let marker = match attachment {
                PostAttachment::Image { image_key } => {
                    self.resolve_image_marker(message_id, &image_key).await
                }
                PostAttachment::File {
                    file_key,
                    file_name,
                } => {
                    self.resolve_file_content(message_id, &file_key, &file_name)
                        .await
                }
            };
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&marker);
        }

        text
    }

    async fn persist_image_marker(
        &self,
        message_id: &str,
        resource_key: &str,
        mime: &str,
        extension: &str,
        bytes: &[u8],
    ) -> String {
        let synth_name = format!("image.{extension}");
        if let Some((path, _)) = self
            .persist_inbound_file(message_id, resource_key, &synth_name, bytes)
            .await
        {
            return format!("[IMAGE:{}]", path.display());
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        format!("[IMAGE:data:{mime};base64,{encoded}]")
    }

    /// Download an image from the Lark API and return an `[IMAGE:...]` marker string.
    /// When `workspace_dir` is configured and saving succeeds, persists under
    /// `{workspace_dir}/lark_files/` and returns `[IMAGE:<path>]`; otherwise
    /// falls back to `[IMAGE:data:{mime};base64,...]`.
    async fn download_image_as_marker(&self, message_id: &str, image_key: &str) -> Option<String> {
        let max_image_bytes = self.attachment_limits().max_image_bytes;
        let url = self.image_resource_url(message_id, image_key);
        let mut retried_token = false;

        loop {
            let token = match self.get_tenant_access_token().await {
                Ok(t) => t,
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "failed to get token for image download"
                    );
                    return None;
                }
            };

            let resp = match self
                .http_client()
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"error": format!("{}", e), "image_key": image_key})
                            ),
                        "image download request failed for"
                    );
                    return None;
                }
            };

            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && !retried_token {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"image_key": image_key})),
                    "image download 401, refreshing token and retrying once"
                );
                drop(resp);
                self.invalidate_token().await;
                retried_token = true;
                continue;
            }

            if !resp.status().is_success() {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "image download failed for {image_key}: status={}",
                        resp.status()
                    )
                );
                return None;
            }

            if let Some(cl) = resp.content_length()
                && cl > max_image_bytes as u64
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "image_key": image_key,
                            "cl": cl,
                            "limit": max_image_bytes,
                        })),
                    "image too large for : bytes exceeds limit"
                );
                return None;
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            let bytes = match read_lark_body_with_limit(resp, max_image_bytes).await {
                Ok(ReadBytesOutcome::Complete(b)) => b,
                Ok(ReadBytesOutcome::TooLarge) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "image_key": image_key,
                                "limit": max_image_bytes,
                            })),
                        "image stream exceeded byte limit"
                    );
                    return None;
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(
                                ::serde_json::json!({"error": format!("{}", e), "image_key": image_key})
                            ),
                        "image body read failed for"
                    );
                    return None;
                }
            };

            if bytes.is_empty() {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!("image body empty for {image_key}")
                );
                return None;
            }

            let mime = lark_detect_image_mime(content_type.as_deref(), &bytes)?;
            let Some(extension) = lark_image_extension(&mime) else {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"image_key": image_key, "mime": mime})),
                    "unsupported image MIME for"
                );
                return None;
            };

            return Some(
                self.persist_image_marker(message_id, image_key, &mime, extension, &bytes)
                    .await,
            );
        }
    }

    /// Download a file from the Lark API and return a text content marker.
    /// When `workspace_dir` is configured, images, binary files, and text files
    /// exceeding `LARK_TEXT_INLINE_MAX_BYTES` are persisted under `lark_files/`.
    /// On missing `workspace_dir` or save failure, falls back to existing
    /// in-memory markers.
    async fn download_file_as_content(
        &self,
        message_id: &str,
        file_key: &str,
        file_name: &str,
    ) -> Option<String> {
        let token = match self.get_tenant_access_token().await {
            Ok(t) => t,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "failed to get token for file download"
                );
                return None;
            }
        };

        let url = self.file_download_url(message_id, file_key);
        let resp = match self
            .http_client()
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", e), "file_key": file_key})
                        ),
                    "file download request failed for"
                );
                return None;
            }
        };

        if !resp.status().is_success() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "file download failed for {file_key}: status={}",
                    resp.status()
                )
            );
            return None;
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let limits = self.attachment_limits();
        let is_image_content_type = lark_is_image_content_type(&content_type);
        let max_bytes = if is_image_content_type {
            limits.max_image_bytes
        } else {
            limits.max_file_bytes
        };

        if let Some(cl) = resp.content_length()
            && cl > max_bytes as u64
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "file_key": file_key,
                        "cl": cl,
                        "limit": max_bytes,
                    })),
                "file too large for : bytes exceeds limit"
            );
            return Some(format!(
                "[ATTACHMENT:{file_name} | size={cl} bytes | too large to inline]"
            ));
        }

        let bytes = match read_lark_body_with_limit(resp, max_bytes).await {
            Ok(ReadBytesOutcome::Complete(b)) => b,
            Ok(ReadBytesOutcome::TooLarge) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "file_key": file_key,
                            "limit": max_bytes,
                        })),
                    "file stream exceeded byte limit"
                );
                return Some(format!(
                    "[ATTACHMENT:{file_name} | size>{max_bytes} bytes | too large to inline]"
                ));
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", e), "file_key": file_key})
                        ),
                    "file body read failed for"
                );
                return None;
            }
        };

        if bytes.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"file_key": file_key})),
                "file body is empty for"
            );
            return None;
        }

        // If the content is image-like, persist with a marker-safe generated name matching the detected MIME
        if is_image_content_type
            && bytes.len() <= limits.max_image_bytes
            && let Some(mime) = lark_detect_image_mime(Some(&content_type), &bytes)
            && let Some(extension) = lark_image_extension(&mime)
        {
            return Some(
                self.persist_image_marker(message_id, file_key, &mime, extension, &bytes)
                    .await,
            );
        }

        // If the file looks like text, inline it; persist full bytes when preview truncates
        if bytes.len() <= limits.max_file_bytes
            && !bytes.contains(&0)
            && (content_type.starts_with("text/")
                || content_type.contains("json")
                || content_type.contains("xml")
                || content_type.contains("yaml")
                || content_type.contains("javascript")
                || content_type.contains("csv")
                || lark_is_text_filename(file_name))
        {
            let text = String::from_utf8_lossy(&bytes);
            let is_truncated = text.len() > LARK_TEXT_INLINE_MAX_BYTES;
            let preview = lark_inline_text_file_preview(text);
            let safe_name = sanitize_lark_file_name(file_name, LARK_SAVED_NAME_MAX_BYTES);
            if is_truncated
                && let Some((path, saved_name)) = self
                    .persist_inbound_file(message_id, file_key, file_name, &bytes)
                    .await
            {
                let ext = lark_preview_extension(&saved_name);
                return Some(format!(
                    "[Document: {saved_name}] {}\n[FILE:{saved_name}]\n```{ext}\n{preview}\n```",
                    path.display()
                ));
            }
            let ext = lark_preview_extension(&safe_name);
            return Some(format!("[FILE:{safe_name}]\n```{ext}\n{preview}\n```"));
        }

        // Binary / non-text file: persist to workspace `lark_files/` when available
        if let Some((path, safe_name)) = self
            .persist_inbound_file(message_id, file_key, file_name, &bytes)
            .await
        {
            return Some(format!("[Document: {safe_name}] {}", path.display()));
        }

        let safe_name = sanitize_lark_file_name(file_name, LARK_SAVED_NAME_MAX_BYTES);
        Some(format!(
            "[ATTACHMENT:{safe_name} | mime={content_type} | size={} bytes]",
            bytes.len()
        ))
    }

    async fn fetch_bot_open_id_with_token(
        &self,
        token: &str,
    ) -> anyhow::Result<(reqwest::StatusCode, serde_json::Value)> {
        let resp = self
            .http_client()
            .get(self.bot_info_url())
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        let status = resp.status();
        let body = resp
            .json::<serde_json::Value>()
            .await
            .unwrap_or_else(|_| serde_json::json!({}));
        Ok((status, body))
    }

    async fn refresh_bot_open_id(&self) -> anyhow::Result<Option<String>> {
        let token = self.get_tenant_access_token().await?;
        let (status, body) = self.fetch_bot_open_id_with_token(&token).await?;

        let body = if should_refresh_lark_tenant_token(status, &body) {
            self.invalidate_token().await;
            let refreshed = self.get_tenant_access_token().await?;
            let (retry_status, retry_body) = self.fetch_bot_open_id_with_token(&refreshed).await?;
            if !retry_status.is_success() {
                anyhow::bail!(
                    "bot info request failed after token refresh: status={retry_status}, body={retry_body}"
                );
            }
            retry_body
        } else {
            if !status.is_success() {
                anyhow::bail!("bot info request failed: status={status}, body={body}");
            }
            body
        };

        let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            anyhow::bail!("bot info failed: code={code}, body={body}");
        }

        let bot_open_id = body
            .pointer("/bot/open_id")
            .or_else(|| body.pointer("/data/bot/open_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);

        self.set_resolved_bot_open_id(bot_open_id.clone());
        Ok(bot_open_id)
    }

    async fn ensure_bot_open_id(&self) {
        if !self.mention_only || self.resolved_bot_open_id().is_some() {
            return;
        }

        match self.refresh_bot_open_id().await {
            Ok(Some(open_id)) => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"open_id": open_id})),
                    "resolved bot open_id"
                );
            }
            Ok(None) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "bot open_id missing from /bot/v3/info response; mention_only group messages will be ignored"
                );
            }
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"err": err.to_string()})),
                    "failed to resolve bot open_id: ; mention_only group messages will be ignored"
                );
            }
        }
    }

    async fn stream_audio_bytes(&self, resp: reqwest::Response) -> anyhow::Result<Vec<u8>> {
        let limit = self.attachment_limits().max_audio_bytes;
        let max_bytes = usize::try_from(limit)
            .map_err(|_| anyhow::Error::msg("max_audio_bytes exceeds platform usize"))?;
        match read_lark_body_with_limit(resp, max_bytes).await? {
            ReadBytesOutcome::Complete(body) => Ok(body),
            ReadBytesOutcome::TooLarge => {
                anyhow::bail!("audio download exceeds {limit} byte limit");
            }
        }
    }

    async fn download_audio_resource(
        &self,
        message_id: &str,
        file_key: &str,
    ) -> anyhow::Result<(Vec<u8>, String)> {
        let url = format!(
            "{}/im/v1/messages/{message_id}/resources/{file_key}?type=file",
            self.api_base()
        );
        let token = self.get_tenant_access_token().await?;
        let resp = self
            .http_client()
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            let body: serde_json::Value =
                serde_json::from_str(&body_text).unwrap_or_else(|_| serde_json::json!({}));

            if should_refresh_lark_tenant_token(status, &body) {
                self.invalidate_token().await;
                let token = self.get_tenant_access_token().await?;
                let resp = self
                    .http_client()
                    .get(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!(
                        "audio download failed after token refresh: {}",
                        resp.status()
                    );
                }
                let bytes = self.stream_audio_bytes(resp).await?;
                return Ok((bytes, inferred_audio_filename(file_key)));
            }

            anyhow::bail!("audio download failed: {}", status);
        }
        let bytes = self.stream_audio_bytes(resp).await?;
        Ok((bytes, inferred_audio_filename(file_key)))
    }

    async fn try_transcribe_audio_message(
        &self,
        message_id: &str,
        content: &str,
        manager: &zeroclaw_providers::transcription::TranscriptionManager,
    ) -> Option<String> {
        let file_key = serde_json::from_str::<serde_json::Value>(content)
            .ok()
            .and_then(|v| {
                v.get("file_key")
                    .and_then(|k| k.as_str())
                    .map(str::to_owned)
            })?;

        let timeout = self.attachment_download_timeout();
        let (audio_data, filename) = match tokio::time::timeout(
            timeout,
            self.download_audio_resource(message_id, &file_key),
        )
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", e), "message_id": message_id})
                        ),
                    "audio download failed for"
                );
                return None;
            }
            Err(_) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "timeout_secs": timeout.as_secs_f64(),
                        })),
                    "audio download timed out"
                );
                return None;
            }
        };

        match manager.transcribe(&audio_data, &filename).await {
            Ok(transcript) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"message_id": message_id})),
                    "audio transcribed for"
                );
                Some(transcript)
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", e), "message_id": message_id})
                        ),
                    "transcription failed for"
                );
                None
            }
        }
    }

    /// Decode an inbound webhook message into a deferred worker item without
    /// doing any network work. The caller claims the message id and hands the
    /// item to the ordered worker so the HTTP response returns promptly while
    /// attachment downloads and transcription happen outside the request.
    fn parse_pending_event_message(
        &self,
        payload: &serde_json::Value,
    ) -> Option<PendingInboundMessage> {
        let event_type = payload
            .pointer("/header/event_type")
            .and_then(|e| e.as_str())
            .unwrap_or("");
        if event_type != "im.message.receive_v1" {
            return None;
        }

        let event = payload.get("event")?;
        let open_id = event
            .pointer("/sender/sender_id/open_id")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        if open_id.is_empty() {
            return None;
        }
        if !self.is_user_allowed(open_id) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"open_id": open_id})),
                "ignoring message from unauthorized user"
            );
            return None;
        }

        let msg_type = event
            .pointer("/message/message_type")
            .and_then(|t| t.as_str())
            .unwrap_or("");
        let chat_type = event
            .pointer("/message/chat_type")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        let mentions = event
            .pointer("/message/mentions")
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default();
        let content_str = event
            .pointer("/message/content")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        let evt_message_id = event
            .pointer("/message/message_id")
            .and_then(|m| m.as_str())
            .unwrap_or("");

        let mut group_gate_checked = false;
        let pending_payload = match msg_type {
            "text" => {
                let extracted = serde_json::from_str::<serde_json::Value>(content_str)
                    .ok()
                    .and_then(|v| {
                        v.get("text")
                            .and_then(|t| t.as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    })?;
                PendingInboundPayload::Ready(resolve_lark_mention_placeholders(
                    &extracted, &mentions,
                ))
            }
            "post" => {
                let parsed = self.parse_gated_post_content(content_str, chat_type, &mentions)?;
                group_gate_checked = true;
                PendingInboundPayload::Post {
                    text: parsed.text,
                    attachments: parsed.attachments,
                }
            }
            "image" => {
                let image_key = serde_json::from_str::<serde_json::Value>(content_str)
                    .ok()
                    .and_then(|v| {
                        v.get("image_key")
                            .and_then(|k| k.as_str())
                            .map(String::from)
                    });
                match image_key {
                    Some(image_key) => PendingInboundPayload::Image { image_key },
                    None => {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            ),
                            "image message missing image_key"
                        );
                        return None;
                    }
                }
            }
            "file" => {
                let parsed = serde_json::from_str::<serde_json::Value>(content_str).ok();
                let file_key = parsed
                    .as_ref()
                    .and_then(|v| v.get("file_key").and_then(|k| k.as_str()))
                    .map(String::from);
                let file_name = parsed
                    .as_ref()
                    .and_then(|v| v.get("file_name").and_then(|n| n.as_str()))
                    .unwrap_or("unknown_file")
                    .to_string();
                match file_key {
                    Some(file_key) => PendingInboundPayload::File {
                        file_key,
                        file_name,
                    },
                    None => {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            ),
                            "file message missing file_key"
                        );
                        return None;
                    }
                }
            }
            "audio" => {
                let Some(manager) = self.transcription_manager.as_ref() else {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "webhook: audio message (transcription not configured)"
                    );
                    return None;
                };
                PendingInboundPayload::Audio {
                    content: content_str.to_string(),
                    manager: Arc::clone(manager),
                }
            }
            "list" => match parse_list_content(content_str) {
                Some(text) => PendingInboundPayload::Ready(text),
                None => {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "list message with no extractable text"
                    );
                    return None;
                }
            },
            _ => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"msg_type": msg_type})),
                    "skipping unsupported message type"
                );
                return None;
            }
        };

        if !group_gate_checked
            && chat_type == "group"
            && !should_respond_in_group(
                self.mention_only,
                self.resolved_bot_open_id().as_deref(),
                &mentions,
                &[],
            )
        {
            return None;
        }

        let timestamp = event
            .pointer("/message/create_time")
            .and_then(|t| t.as_str())
            .and_then(|t| t.parse::<u64>().ok())
            // Lark timestamps are in milliseconds
            .map(|ms| ms / 1000)
            .unwrap_or_else(current_unix_timestamp_secs);
        let chat_id = event
            .pointer("/message/chat_id")
            .and_then(|c| c.as_str())
            .unwrap_or(open_id);

        Some(PendingInboundMessage {
            message_id: evt_message_id.to_string(),
            chat_id: chat_id.to_string(),
            sender_open_id: open_id.to_string(),
            timestamp,
            payload: pending_payload,
        })
    }

    pub async fn parse_event_payload_async(
        &self,
        payload: &serde_json::Value,
    ) -> Vec<ChannelMessage> {
        let event_type = payload
            .pointer("/header/event_type")
            .and_then(|e| e.as_str())
            .unwrap_or("");
        if event_type != "im.message.receive_v1" {
            return vec![];
        }

        let msg_type = payload
            .pointer("/event/message/message_type")
            .and_then(|t| t.as_str())
            .unwrap_or("");

        if msg_type != "audio" {
            return self.parse_event_payload(payload).await;
        }

        let Some(manager) = self.transcription_manager.as_deref() else {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "webhook: audio message (transcription not configured)"
            );
            return vec![];
        };

        let open_id = payload
            .pointer("/event/sender/sender_id/open_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !self.is_user_allowed(open_id) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"open_id": open_id})),
                "ignoring audio from unauthorized user"
            );
            return vec![];
        }

        let message_id = payload
            .pointer("/event/message/message_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let content = payload
            .pointer("/event/message/content")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let chat_id = payload
            .pointer("/event/message/chat_id")
            .and_then(|v| v.as_str())
            .unwrap_or(open_id);

        let chat_type = payload
            .pointer("/event/message/chat_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mentions = payload
            .pointer("/event/message/mentions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let bot_open_id = self.resolved_bot_open_id();
        if chat_type == "group"
            && !should_respond_in_group(
                self.mention_only,
                bot_open_id.as_deref(),
                &mentions,
                &Vec::new(),
            )
        {
            return vec![];
        }

        let Some(text) = self
            .try_transcribe_audio_message(message_id, content, manager)
            .await
        else {
            return vec![];
        };

        let timestamp = payload
            .pointer("/event/message/create_time")
            .and_then(|t| t.as_str())
            .and_then(|t| t.parse::<u64>().ok())
            .map(|ms| ms / 1000)
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            });

        vec![ChannelMessage {
            id: message_id.to_string(),
            sender: self.resolve_sender(chat_id, Some(open_id)).to_string(),
            reply_target: chat_id.to_string(),
            content: text,
            channel: self.channel_name().to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp,
            thread_ts: None,
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        }]
    }

    async fn send_text_once(
        &self,
        url: &str,
        token: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<(reqwest::StatusCode, serde_json::Value)> {
        let resp = self
            .http_client()
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .json(body)
            .send()
            .await?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        let parsed = serde_json::from_str::<serde_json::Value>(&raw)
            .unwrap_or_else(|_| serde_json::json!({ "raw": raw }));
        Ok((status, parsed))
    }

    async fn send_json_with_token_refresh(
        &self,
        url: &str,
        token: &mut String,
        body: &serde_json::Value,
        context: &str,
    ) -> anyhow::Result<()> {
        let (status, response) = self.send_text_once(url, token, body).await?;

        if should_refresh_lark_tenant_token(status, &response) {
            self.invalidate_token().await;
            *token = self.get_tenant_access_token().await?;
            let (retry_status, retry_response) = self.send_text_once(url, token, body).await?;

            if should_refresh_lark_tenant_token(retry_status, &retry_response) {
                anyhow::bail!(
                    "send failed after token refresh: status={retry_status}, body={retry_response}"
                );
            }

            ensure_lark_send_success(retry_status, &retry_response, context)?;
        } else {
            ensure_lark_send_success(status, &response, context)?;
        }

        Ok(())
    }

    async fn post_multipart_once(
        &self,
        url: &str,
        token: &str,
        form: Form,
    ) -> anyhow::Result<(reqwest::StatusCode, serde_json::Value)> {
        let resp = self
            .http_client()
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .multipart(form)
            .send()
            .await?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        let parsed = serde_json::from_str::<serde_json::Value>(&raw)
            .unwrap_or_else(|_| serde_json::json!({ "raw": raw }));
        Ok((status, parsed))
    }

    async fn upload_lark_image(
        &self,
        token: &mut String,
        marker: &LarkResolvedMediaMarker,
    ) -> anyhow::Result<String> {
        let url = format!("{}/im/v1/images", self.api_base());
        let form = build_lark_image_upload_form(marker).await?;
        let (status, response) = self.post_multipart_once(&url, token, form).await?;
        let response = if should_refresh_lark_tenant_token(status, &response) {
            self.invalidate_token().await;
            *token = self.get_tenant_access_token().await?;
            let retry_form = build_lark_image_upload_form(marker).await?;
            let (retry_status, retry_response) =
                self.post_multipart_once(&url, token, retry_form).await?;
            if should_refresh_lark_tenant_token(retry_status, &retry_response) {
                anyhow::bail!(
                    "upload image failed after token refresh: status={retry_status}, body={retry_response}"
                );
            }
            ensure_lark_send_success(retry_status, &retry_response, "upload image")?;
            retry_response
        } else {
            ensure_lark_send_success(status, &response, "upload image")?;
            response
        };

        response
            .pointer("/data/image_key")
            .or_else(|| response.get("image_key"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow::Error::msg("Lark/Feishu image upload returned no image_key"))
    }

    async fn upload_lark_file(
        &self,
        token: &mut String,
        marker: &LarkResolvedMediaMarker,
        file_type: &'static str,
    ) -> anyhow::Result<String> {
        let url = format!("{}/im/v1/files", self.api_base());
        let form = build_lark_file_upload_form(marker, file_type).await?;
        let (status, response) = self.post_multipart_once(&url, token, form).await?;
        let response = if should_refresh_lark_tenant_token(status, &response) {
            self.invalidate_token().await;
            *token = self.get_tenant_access_token().await?;
            let retry_form = build_lark_file_upload_form(marker, file_type).await?;
            let (retry_status, retry_response) =
                self.post_multipart_once(&url, token, retry_form).await?;
            if should_refresh_lark_tenant_token(retry_status, &retry_response) {
                anyhow::bail!(
                    "upload file failed after token refresh: status={retry_status}, body={retry_response}"
                );
            }
            ensure_lark_send_success(retry_status, &retry_response, "upload file")?;
            retry_response
        } else {
            ensure_lark_send_success(status, &response, "upload file")?;
            response
        };

        response
            .pointer("/data/file_key")
            .or_else(|| response.get("file_key"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow::Error::msg("Lark/Feishu file upload returned no file_key"))
    }

    async fn prepare_lark_media_marker(
        &self,
        token: &mut String,
        marker: &LarkResolvedMediaMarker,
    ) -> anyhow::Result<LarkPreparedMediaMessage> {
        let (msg_type, content) = match marker.kind {
            LarkOutgoingMediaKind::Image => {
                let image_key = self.upload_lark_image(token, marker).await?;
                ("image", serde_json::json!({ "image_key": image_key }))
            }
            LarkOutgoingMediaKind::File { file_type } => {
                let file_key = self.upload_lark_file(token, marker, file_type).await?;
                ("file", serde_json::json!({ "file_key": file_key }))
            }
        };

        Ok(LarkPreparedMediaMessage { msg_type, content })
    }

    async fn send_lark_media_message(
        &self,
        token: &mut String,
        recipient: &str,
        media: &LarkPreparedMediaMessage,
    ) -> anyhow::Result<()> {
        let body = serde_json::json!({
            "receive_id": recipient,
            "msg_type": media.msg_type,
            "content": media.content.to_string(),
        });
        let url = self.send_message_url(recipient);
        self.send_json_with_token_refresh(&url, token, &body, "media send")
            .await
    }

    /// Parse an event callback payload and extract messages.
    /// Supports text, post, image, and file message types.
    pub async fn parse_event_payload(&self, payload: &serde_json::Value) -> Vec<ChannelMessage> {
        let mut messages = Vec::new();

        // Lark event v2 structure:
        // { "header": { "event_type": "im.message.receive_v1" }, "event": { "message": { ... }, "sender": { ... } } }
        let event_type = payload
            .pointer("/header/event_type")
            .and_then(|e| e.as_str())
            .unwrap_or("");

        if event_type != "im.message.receive_v1" {
            return messages;
        }

        let event = match payload.get("event") {
            Some(e) => e,
            None => return messages,
        };

        // Extract sender open_id
        let open_id = event
            .pointer("/sender/sender_id/open_id")
            .and_then(|s| s.as_str())
            .unwrap_or("");

        if open_id.is_empty() {
            return messages;
        }

        // Check allowlist
        if !self.is_user_allowed(open_id) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"open_id": open_id})),
                "ignoring message from unauthorized user"
            );
            return messages;
        }

        // Extract message content (text and post supported)
        let msg_type = event
            .pointer("/message/message_type")
            .and_then(|t| t.as_str())
            .unwrap_or("");

        let chat_type = event
            .pointer("/message/chat_type")
            .and_then(|c| c.as_str())
            .unwrap_or("");

        let mentions = event
            .pointer("/message/mentions")
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default();

        let content_str = event
            .pointer("/message/content")
            .and_then(|c| c.as_str())
            .unwrap_or("");

        let evt_message_id = event
            .pointer("/message/message_id")
            .and_then(|m| m.as_str())
            .unwrap_or("");

        // Check group mention requirement before downloading/persisting non-post attachments.
        // `post` messages are checked after JSON parsing so `post_mentioned_open_ids` are honored.
        let bot_open_id = self.resolved_bot_open_id();
        if chat_type == "group"
            && msg_type != "post"
            && !should_respond_in_group(self.mention_only, bot_open_id.as_deref(), &mentions, &[])
        {
            return messages;
        }

        let mut group_gate_checked = false;
        let (text, post_mentioned_open_ids): (String, Vec<String>) = match msg_type {
            "text" => {
                let extracted = serde_json::from_str::<serde_json::Value>(content_str)
                    .ok()
                    .and_then(|v| {
                        v.get("text")
                            .and_then(|t| t.as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    });
                match extracted {
                    Some(t) => (resolve_lark_mention_placeholders(&t, &mentions), Vec::new()),
                    None => return messages,
                }
            }
            "post" => {
                match self
                    .prepare_post_content(evt_message_id, content_str, chat_type, &mentions)
                    .await
                {
                    Some((text, mentioned_open_ids)) => {
                        group_gate_checked = true;
                        (text, mentioned_open_ids)
                    }
                    None => return messages,
                }
            }
            "image" => {
                let image_key = serde_json::from_str::<serde_json::Value>(content_str)
                    .ok()
                    .and_then(|v| {
                        v.get("image_key")
                            .and_then(|k| k.as_str())
                            .map(String::from)
                    });
                match image_key {
                    Some(key) => {
                        let marker = self.resolve_image_marker(evt_message_id, &key).await;
                        (marker, Vec::new())
                    }
                    None => {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            ),
                            "image message missing image_key"
                        );
                        return messages;
                    }
                }
            }
            "file" => {
                let parsed = serde_json::from_str::<serde_json::Value>(content_str).ok();
                let file_key = parsed
                    .as_ref()
                    .and_then(|v| v.get("file_key").and_then(|k| k.as_str()))
                    .map(String::from);
                let file_name = parsed
                    .as_ref()
                    .and_then(|v| v.get("file_name").and_then(|n| n.as_str()))
                    .unwrap_or("unknown_file")
                    .to_string();
                match file_key {
                    Some(key) => {
                        let content = self
                            .resolve_file_content(evt_message_id, &key, &file_name)
                            .await;
                        (content, Vec::new())
                    }
                    None => {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            ),
                            "file message missing file_key"
                        );
                        return messages;
                    }
                }
            }
            "list" => match parse_list_content(content_str) {
                Some(t) => (t, Vec::new()),
                None => {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "list message with no extractable text"
                    );
                    return messages;
                }
            },
            _ => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"msg_type": msg_type})),
                    "skipping unsupported message type"
                );
                return messages;
            }
        };

        let bot_open_id = self.resolved_bot_open_id();
        if !group_gate_checked
            && chat_type == "group"
            && !should_respond_in_group(
                self.mention_only,
                bot_open_id.as_deref(),
                &mentions,
                &post_mentioned_open_ids,
            )
        {
            return messages;
        }

        let timestamp = event
            .pointer("/message/create_time")
            .and_then(|t| t.as_str())
            .and_then(|t| t.parse::<u64>().ok())
            // Lark timestamps are in milliseconds
            .map(|ms| ms / 1000)
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            });

        let chat_id = event
            .pointer("/message/chat_id")
            .and_then(|c| c.as_str())
            .unwrap_or(open_id);

        messages.push(ChannelMessage {
            id: evt_message_id.to_string(),
            sender: self.resolve_sender(chat_id, Some(open_id)).to_string(),
            reply_target: chat_id.to_string(),
            content: text,
            channel: self.channel_name().to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp,
            thread_ts: None,
            interruption_scope_id: None,
            attachments: vec![],
            subject: None,

            ..Default::default()
        });

        messages
    }
}

impl ::zeroclaw_api::attribution::Attributable for LarkChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::Lark)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for LarkChannel {
    fn name(&self) -> &str {
        self.channel_name()
    }

    async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
        let mut token = self.get_tenant_access_token().await?;
        let url = self.send_message_url(&message.recipient);
        let (text_content, raw_markers) = if message.inline_attachments {
            super::util::parse_attachment_markers(&message.content)
        } else {
            (message.content.clone(), Vec::new())
        };
        let markers = raw_markers
            .into_iter()
            .filter_map(|(kind, target)| lark_outgoing_media_from_marker(kind, target))
            .collect::<Vec<_>>();
        let resolved_markers = markers
            .iter()
            .map(|marker| resolve_lark_media_marker(marker, self.workspace_dir.as_deref()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut prepared_media = Vec::with_capacity(resolved_markers.len());
        for marker in &resolved_markers {
            prepared_media.push(self.prepare_lark_media_marker(&mut token, marker).await?);
        }

        if !text_content.is_empty() || markers.is_empty() {
            let chunks = split_card_markdown(&text_content, LARK_CARD_MARKDOWN_MAX_BYTES);
            for chunk in &chunks {
                let body = build_interactive_card_body(&message.recipient, chunk);
                self.send_json_with_token_refresh(&url, &mut token, &body, "text send")
                    .await?;
            }
        }

        for media in &prepared_media {
            self.send_lark_media_message(&mut token, &message.recipient, media)
                .await?;
        }

        Ok(())
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
        use zeroclaw_config::schema::LarkReceiveMode;
        match self.receive_mode {
            LarkReceiveMode::Websocket => self.listen_ws(tx).await,
            LarkReceiveMode::Webhook => self.listen_http(tx).await,
        }
    }

    async fn health_check(&self) -> bool {
        self.get_tenant_access_token().await.is_ok()
    }

    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // No typing-indicator API on the Lark/Feishu Open Platform.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn inbound_ack(&self, message_id: &str) -> Option<InboundAck> {
        self.take_inbound_ack(message_id)
    }

    async fn add_reaction(
        &self,
        _channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> anyhow::Result<()> {
        // When the per-channel or global `[channels].ack_reactions` is
        // `false`, all reaction paths (Lark-local fast-ack spawns in
        // `listen_ws` / `listen_http` and the generic orchestrator
        // add_reaction / remove_reaction calls) become no-ops.
        if !self.ack_reactions {
            return Ok(());
        }

        if message_id.is_empty() {
            return Ok(());
        }

        {
            let cache = self.reaction_ids.lock().await;
            if cache.contains_key(&(message_id.to_string(), emoji.to_string())) {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "emoji": emoji,
                            "error_key": "lark.add_reaction.cache_hit_dedupe",
                        })),
                    "Lark add_reaction: cache hit, skipping duplicate POST"
                );
                return Ok(());
            }
        }

        let emoji_type = match unicode_to_lark_emoji_type(emoji) {
            Some(t) => t,
            None => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "emoji": emoji,
                            "error_key": "lark.add_reaction.no_emoji_mapping",
                        })),
                    "Lark add_reaction: no emoji_type mapping for unicode, skipping"
                );
                return Ok(());
            }
        };

        let mut token = self.get_tenant_access_token().await?;

        let mut retried = false;
        loop {
            let response = self
                .post_message_reaction_with_token(message_id, &token, emoji_type)
                .await?;

            if response.status().as_u16() == 401 && !retried {
                self.invalidate_token().await;
                token = self.get_tenant_access_token().await?;
                retried = true;
                continue;
            }

            if !response.status().is_success() {
                let status = response.status();
                let err_body = response.text().await.unwrap_or_default();
                anyhow::bail!(
                    "Lark add_reaction failed for {message_id}: status={status}, body={err_body}"
                );
            }

            let payload: serde_json::Value = response.json().await?;
            let code = payload.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
            if code != 0 {
                let msg = payload
                    .get("msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "code": code,
                            "message_id": message_id,
                            "msg": msg,
                            "error_key": "lark.add_reaction.non_zero_code",
                        })),
                    "Lark add_reaction returned non-zero code"
                );
            } else if let Some(reaction_id) = payload
                .pointer("/data/reaction_id")
                .and_then(|v| v.as_str())
            {
                self.reaction_ids.lock().await.insert(
                    (message_id.to_string(), emoji.to_string()),
                    reaction_id.to_string(),
                );
            }
            return Ok(());
        }
    }

    async fn remove_reaction(
        &self,
        _channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> anyhow::Result<()> {
        // When the per-channel or global `[channels].ack_reactions` is
        // `false`, all reaction paths become no-ops.
        if !self.ack_reactions {
            return Ok(());
        }

        if message_id.is_empty() {
            return Ok(());
        }

        let reaction_id = {
            let mut cache = self.reaction_ids.lock().await;
            cache.remove(&(message_id.to_string(), emoji.to_string()))
        };
        let Some(reaction_id) = reaction_id else {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "message_id": message_id,
                        "emoji": emoji,
                    })),
                "Lark remove_reaction: cache miss, skipping"
            );
            return Ok(());
        };

        let mut token = self.get_tenant_access_token().await?;
        let url = self.delete_message_reaction_url(message_id, &reaction_id);

        let mut retried = false;
        loop {
            let response = self
                .http_client()
                .delete(&url)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await?;

            if response.status().as_u16() == 401 && !retried {
                self.invalidate_token().await;
                token = self.get_tenant_access_token().await?;
                retried = true;
                continue;
            }

            if !response.status().is_success() {
                let status = response.status();
                let err_body = response.text().await.unwrap_or_default();
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "reaction_id": reaction_id,
                            "status": status.as_u16(),
                            "body": err_body,
                            "error_key": "lark.remove_reaction.http_failure",
                        })),
                    "Lark remove_reaction failed"
                );
                return Ok(());
            }

            let payload: serde_json::Value = response.json().await?;
            let code = payload.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
            match code {
                0 => {}
                231_003 | 231_007 | 231_010 | 231_011 => {
                    let msg = payload
                        .get("msg")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(::serde_json::json!({
                                "code": code,
                                "msg": msg,
                                "message_id": message_id,
                            })),
                        "Lark remove_reaction: server-side stale state"
                    );
                }
                _ => {
                    let msg = payload
                        .get("msg")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "code": code,
                                "message_id": message_id,
                                "msg": msg,
                                "error_key": "lark.remove_reaction.non_zero_code",
                            })),
                        "Lark remove_reaction returned non-zero code"
                    );
                }
            }
            return Ok(());
        }
    }

    /// Delegates to [`Self::request_approval_attributed`] and drops the
    /// provenance, so the prompt/timeout logic lives in exactly one place.
    async fn request_approval(
        &self,
        recipient: &str,
        request: &zeroclaw_api::channel::ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::ChannelApprovalResponse>> {
        Ok(self
            .request_approval_attributed(recipient, request)
            .await?
            .map(|attributed| attributed.response))
    }

    async fn request_approval_attributed(
        &self,
        recipient: &str,
        request: &zeroclaw_api::channel::ChannelApprovalRequest,
    ) -> anyhow::Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
        // This approval card interprets its body as Markdown, not literal data.
        if zeroclaw_api::is_strict_session_prompt_approval(request) {
            return Ok(None);
        }
        let approval_id = Uuid::new_v4().to_string();
        let card = build_approval_card(
            &approval_id,
            &request.tool_name,
            &request.arguments_summary,
            request.position_counter(),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_approvals.lock().await.insert(
            approval_id.clone(),
            PendingApproval {
                sender: tx,
                destination: recipient.to_string(),
                message_id: String::new(),
                tool_name: request.tool_name.clone(),
                arguments_summary: request.arguments_summary.clone(),
            },
        );
        let mut guard = crate::util::PendingApprovalGuard::new(
            Arc::clone(&self.pending_approvals),
            approval_id.clone(),
        );

        let send_result = async {
            let token = self.get_tenant_access_token().await?;
            let url = self.send_message_url(recipient);
            let body = serde_json::json!({
                "receive_id": recipient,
                "receive_id_type": lark_receive_id_type_for(recipient),
                "msg_type": "interactive",
                "content": serde_json::to_string(&card)?,
            });

            let response_body = {
                let (status, resp) = self.send_text_once(&url, &token, &body).await?;
                if should_refresh_lark_tenant_token(status, &resp) {
                    self.invalidate_token().await;
                    let new_token = self.get_tenant_access_token().await?;
                    let (retry_status, retry_body) =
                        self.send_text_once(&url, &new_token, &body).await?;
                    ensure_lark_send_success(retry_status, &retry_body, "approval retry")?;
                    retry_body
                } else {
                    ensure_lark_send_success(status, &resp, "approval")?;
                    resp
                }
            };

            let message_id = response_body
                .pointer("/data/message_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(
                            module_path!(),
                            ::zeroclaw_log::Action::Note
                        )
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"approval_id": approval_id})),
                        "Lark: approval card sent but no data.message_id in response — post-click card update will be skipped"
                    );
                    String::new()
                });
            anyhow::Ok(message_id)
        }
        .await;

        match send_result {
            Ok(message_id) => {
                if let Some(pending) = self.pending_approvals.lock().await.get_mut(&approval_id) {
                    pending.message_id = message_id;
                }
            }
            Err(err) => {
                guard.remove().await;
                return Err(err);
            }
        }

        Ok(Some(self.wait_for_decision(rx, &mut guard).await))
    }

    fn supports_draft_updates(&self) -> bool {
        matches!(self.stream_mode, StreamMode::Partial)
    }

    async fn send_draft(&self, message: &SendMessage) -> anyhow::Result<Option<String>> {
        if !matches!(self.stream_mode, StreamMode::Partial) {
            return Ok(None);
        }

        let placeholder = truncate_card_markdown(
            if message.content.is_empty() {
                "_processing…_"
            } else {
                message.content.as_str()
            },
            LARK_CARD_MARKDOWN_MAX_BYTES,
        );
        let body = build_interactive_card_body(&message.recipient, &placeholder);
        let url = self.send_message_url(&message.recipient);

        let (status, response) = match self.patch_or_send_once(&url, &body, false).await {
            Ok(r) => r,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"err": format!("{err}")})),
                    "Lark: send_draft failed, falling back to send()"
                );
                return Ok(None);
            }
        };

        if !status.is_success() || extract_lark_response_code(&response).unwrap_or(0) != 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "status": status.as_u16(),
                        "body": response,
                    })),
                "Lark: send_draft non-success, falling back to send()"
            );
            return Ok(None);
        }

        let message_id = response
            .pointer("/data/message_id")
            .and_then(|v| v.as_str())
            .map(String::from);

        Ok(message_id)
    }

    async fn update_draft(
        &self,
        _recipient: &str,
        message_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        if message_id.is_empty() {
            return Ok(());
        }

        {
            let mut guard = self.last_draft_edit.lock().await;
            if let Some(last) = guard.get(message_id) {
                let elapsed_ms = u64::try_from(last.elapsed().as_millis()).unwrap_or(u64::MAX);
                if elapsed_ms < self.draft_update_interval_ms {
                    return Ok(());
                }
            }
            guard.insert(message_id.to_string(), Instant::now());
        }

        let rendered = truncate_card_markdown(text, LARK_CARD_MARKDOWN_MAX_BYTES);
        self.patch_card_content(message_id, &rendered).await
    }

    /// Same wire shape as `update_draft`; kept as a separate trait method so
    /// callers can later distinguish progress chrome from response content
    /// without changing the calling sites.
    async fn update_draft_progress(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> anyhow::Result<()> {
        self.update_draft(recipient, message_id, text).await
    }

    /// Commit the final response into the draft card. The first chunk is
    /// PATCH-applied to the existing message_id; any overflow chunks are
    /// posted as fresh interactive cards (with a single token-refresh retry
    /// each) so long responses still land in full.
    async fn finalize_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
        _suppress_voice: bool,
    ) -> anyhow::Result<()> {
        if message_id.is_empty() {
            return self.send(&SendMessage::new(text, recipient)).await;
        }

        self.last_draft_edit.lock().await.remove(message_id);

        let mut token = self.get_tenant_access_token().await?;
        let (text_content, raw_markers) = super::util::parse_attachment_markers(text);
        let markers = raw_markers
            .into_iter()
            .filter_map(|(kind, target)| lark_outgoing_media_from_marker(kind, target))
            .collect::<Vec<_>>();
        let resolved_markers = markers
            .iter()
            .map(|marker| resolve_lark_media_marker(marker, self.workspace_dir.as_deref()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut prepared_media = Vec::with_capacity(resolved_markers.len());
        for marker in &resolved_markers {
            prepared_media.push(self.prepare_lark_media_marker(&mut token, marker).await?);
        }

        let chunks = split_card_markdown(&text_content, LARK_CARD_MARKDOWN_MAX_BYTES);
        let first = chunks.first().map(String::as_str).unwrap_or("");
        self.patch_card_content(message_id, first).await?;

        if chunks.len() > 1 {
            let url = self.send_message_url(recipient);
            for chunk in &chunks[1..] {
                let body = build_interactive_card_body(recipient, chunk);
                self.send_json_with_token_refresh(&url, &mut token, &body, "finalize_draft chunk")
                    .await?;
            }
        }

        for media in &prepared_media {
            self.send_lark_media_message(&mut token, recipient, media)
                .await?;
        }

        Ok(())
    }

    async fn cancel_draft(&self, recipient: &str, message_id: &str) -> anyhow::Result<()> {
        let result = self
            .update_draft(recipient, message_id, "_(cancelled)_")
            .await;
        self.last_draft_edit.lock().await.remove(message_id);
        result
    }
}

impl LarkChannel {
    async fn patch_card_content(&self, message_id: &str, markdown: &str) -> anyhow::Result<()> {
        let url = self.patch_message_url(message_id);
        let body = serde_json::json!({
            "content": build_card_content(markdown),
        });

        // First PATCH attempt — soft-fail transport errors instead of
        // propagating them. The streaming caller invokes this per token,
        // so a single transport hiccup must not break the token loop.
        let (status, response) = match self.patch_or_send_once(&url, &body, true).await {
            Ok(pair) => pair,
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "error": format!("{err}"),
                            "error_key": "lark.draft_patch.transport_failure",
                        })),
                    "Lark: draft PATCH transport-failed (soft)"
                );
                return Ok(());
            }
        };

        let body_for_inspect = if should_refresh_lark_tenant_token(status, &response) {
            self.invalidate_token().await;
            // Retry PATCH after token refresh — same soft-fail discipline:
            // a transport error on the retry must not propagate.
            let (retry_status, retry_response) = match self
                .patch_or_send_once(&url, &body, true)
                .await
            {
                Ok(pair) => pair,
                Err(err) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note,)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "message_id": message_id,
                                "error": format!("{err}"),
                                "error_key": "lark.draft_patch.transport_failure_on_retry",
                            })),
                        "Lark: draft PATCH retry transport-failed (soft)"
                    );
                    return Ok(());
                }
            };
            if should_refresh_lark_tenant_token(retry_status, &retry_response) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "body": retry_response,
                            "error_key": "lark.draft_patch.unauthorized_after_refresh",
                        })),
                    "Lark: draft PATCH still unauthorized after token refresh"
                );
                return Ok(());
            }
            retry_response
        } else {
            response
        };

        let code = extract_lark_response_code(&body_for_inspect).unwrap_or(0);
        if code == LARK_DRAFT_RATE_LIMIT_CODE {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "message_id": message_id,
                        "error_key": "lark.draft_patch.rate_limited",
                    })),
                "Lark: draft PATCH rate-limited (code=230020)"
            );
            return Ok(());
        }
        if code != 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "message_id": message_id,
                        "code": code,
                        "body": body_for_inspect,
                        "error_key": "lark.draft_patch.non_zero_code",
                    })),
                "Lark: draft PATCH soft-failed"
            );
        }
        Ok(())
    }
}

impl LarkChannel {
    /// Wait for the user's approval click; on timeout, evict the pending entry
    /// and synthesize a `Deny` response. Never panics.
    ///
    /// The returned provenance separates a real click from the synthesized
    /// deny, so the caller does not report an operator refusal nobody made.
    async fn wait_for_decision(
        &self,
        rx: tokio::sync::oneshot::Receiver<zeroclaw_api::channel::ChannelApprovalResponse>,
        guard: &mut crate::util::PendingApprovalGuard<PendingApproval>,
    ) -> zeroclaw_api::channel::AttributedApprovalResponse {
        use zeroclaw_api::channel::{
            ApprovalSource, AttributedApprovalResponse, ChannelApprovalResponse,
        };
        match tokio::time::timeout(Duration::from_secs(self.approval_timeout_secs), rx).await {
            Ok(Ok(response)) => {
                guard.disarm();
                AttributedApprovalResponse::operator(response)
            }
            Ok(Err(_)) => {
                guard.remove().await;
                AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    ApprovalSource::Unreachable,
                )
            }
            Err(_) => {
                guard.remove().await;
                AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    ApprovalSource::TimedOut,
                )
            }
        }
    }

    /// PATCH an approval card to its resolved state. Soft-fails on every error
    /// path (transport / token refresh / rate-limited / non-zero code) — never
    /// propagates to the caller, since the user-visible decision is already
    /// delivered via the oneshot.
    async fn patch_approval_card_resolved(
        &self,
        message_id: &str,
        tool_name: &str,
        arguments_summary: &str,
        decision: zeroclaw_api::channel::ChannelApprovalResponse,
    ) {
        let card = build_resolved_approval_card(tool_name, arguments_summary, decision.clone());
        let url = self.patch_message_url(message_id);
        let body = serde_json::json!({
            "content": card.to_string(),
        });

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "message_id": message_id,
                    "decision": format!("{decision:?}"),
                })),
            "Lark: approval card PATCH dispatching"
        );

        let (status, response) = match self.patch_or_send_once(&url, &body, true).await {
            Ok(pair) => pair,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "message_id": message_id,
                            "error": e.to_string(),
                        })),
                    "Lark: approval card PATCH transport error"
                );
                return;
            }
        };

        let final_body = if should_refresh_lark_tenant_token(status, &response) {
            self.invalidate_token().await;
            match self.patch_or_send_once(&url, &body, true).await {
                Ok((retry_status, retry_response)) => {
                    if should_refresh_lark_tenant_token(retry_status, &retry_response) {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Send
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "message_id": message_id,
                                "body": retry_response.to_string(),
                            })),
                            "Lark: approval card PATCH still unauthorized after token refresh"
                        );
                        return;
                    }
                    retry_response
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "message_id": message_id,
                                "error": e.to_string(),
                            })),
                        "Lark: approval card PATCH retry transport error"
                    );
                    return;
                }
            }
        } else {
            response
        };

        let code = extract_lark_response_code(&final_body).unwrap_or(0);
        if code == LARK_DRAFT_RATE_LIMIT_CODE {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "message_id": message_id,
                        "code": LARK_DRAFT_RATE_LIMIT_CODE,
                    })),
                "Lark: approval card PATCH rate-limited"
            );
        } else if code != 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "message_id": message_id,
                        "code": code,
                        "status": status.to_string(),
                        "body": final_body.to_string(),
                    })),
                "Lark: approval card PATCH soft-failed"
            );
        } else {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Send)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "message_id": message_id,
                        "status": status.to_string(),
                    })),
                "Lark: approval card PATCH succeeded"
            );
        }
    }

    /// Single-shot HTTP request used by `patch_approval_card_resolved`. Builds
    /// PATCH (when `is_patch=true`) or POST request with current tenant token,
    /// returns parsed JSON body and the HTTP status. Caller decides whether to
    /// retry on token refresh.
    async fn patch_or_send_once(
        &self,
        url: &str,
        body: &serde_json::Value,
        is_patch: bool,
    ) -> anyhow::Result<(reqwest::StatusCode, serde_json::Value)> {
        let token = self.get_tenant_access_token().await?;
        let builder = if is_patch {
            self.http_client().patch(url)
        } else {
            self.http_client().post(url)
        };
        let resp = builder
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .json(body)
            .send()
            .await?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        let parsed = serde_json::from_str::<serde_json::Value>(&raw)
            .unwrap_or_else(|_| serde_json::json!({ "raw": raw }));
        Ok((status, parsed))
    }

    /// Route card-action envelopes before either ingress treats them as ordinary messages.
    /// Returns `true` once the envelope is consumed, even when the callback is rejected.
    async fn handle_card_action_ingress(
        &self,
        event_type: &str,
        event_payload: Option<&serde_json::Value>,
    ) -> bool {
        if event_type != "card.action.trigger" {
            return false;
        }
        let Some(event_payload) = event_payload else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Dispatch)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "Lark card action ingress: missing event payload"
            );
            return true;
        };
        if let Err(e) = self.handle_card_action_event(event_payload).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Dispatch)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": e.to_string()})),
                "Lark card action ingress: callback rejected"
            );
        }
        true
    }

    async fn handle_card_action_event(
        &self,
        event_payload: &serde_json::Value,
    ) -> anyhow::Result<()> {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Receive).with_attrs(
                ::serde_json::json!({
                    "sanitized_payload": sanitize_card_action_payload(event_payload),
                })
            ),
            "card.action.trigger sanitized payload"
        );

        let value = event_payload
            .pointer("/action/value")
            .or_else(|| event_payload.pointer("/action/behaviors/0/value"))
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "card.action.trigger: missing event.action.value or event.action.behaviors[0].value"
                );
                anyhow::Error::msg(
                    "card.action.trigger: missing event.action.value or event.action.behaviors[0].value",
                )
            })?;

        let approval_id = value
            .get("approval_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "card.action.trigger: missing approval_id in value"
                );
                anyhow::Error::msg("card.action.trigger: missing approval_id in value")
            })?;

        let decision_str = value
            .get("decision")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "card.action.trigger: missing decision in value"
                );
                anyhow::Error::msg("card.action.trigger: missing decision in value")
            })?;

        let decision = match decision_str {
            "approve" => ChannelApprovalResponse::Approve,
            "deny" => ChannelApprovalResponse::Deny,
            "always" => ChannelApprovalResponse::AlwaysApprove,
            other => {
                // Do NOT resolve the pending approval. `wait_for_decision`
                // stamps every value received on the oneshot as
                // `ApprovalSource::Operator`, so synthesizing a Deny here would
                // reach the gate as "Denied by user." for a card action no
                // operator ever took -- the exact false attribution this change
                // exists to remove. Leaving the approval pending lets it resolve
                // through the timeout path, which carries runtime provenance.
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"decision_str": other})),
                    "Lark: unknown approval decision — rejecting the callback without resolving the approval"
                );
                return Err(anyhow::Error::msg(
                    "card.action.trigger: unknown decision value",
                ));
            }
        };

        let responder = event_payload
            .pointer("/operator/open_id")
            .or_else(|| event_payload.pointer("/operator/operator_id/open_id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let destination = event_payload
            .pointer("/context/open_chat_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let pending = self
            .take_pending_approval(approval_id, responder, destination)
            .await;
        let Some(pending) = pending else {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "approval_id": approval_id,
                        "decision": format!("{decision:?}"),
                    })),
                "Lark: card action for unknown/expired approval_id"
            );
            return Ok(());
        };

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Receive)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "approval_id": approval_id,
                    "decision": format!("{decision:?}"),
                    "message_id": pending.message_id,
                    "has_message_id": !pending.message_id.is_empty(),
                })),
            "Lark: card action received"
        );

        let _ = pending.sender.send(decision.clone());

        if !pending.message_id.is_empty() {
            self.patch_approval_card_resolved(
                &pending.message_id,
                &pending.tool_name,
                &pending.arguments_summary,
                decision,
            )
            .await;
        }

        Ok(())
    }

    async fn take_pending_approval(
        &self,
        approval_id: &str,
        responder: &str,
        destination: &str,
    ) -> Option<PendingApproval> {
        if responder.is_empty() || destination.is_empty() || !self.is_user_allowed(responder) {
            return None;
        }

        let mut pending_approvals = self.pending_approvals.lock().await;
        let destination_matches = pending_approvals
            .get(approval_id)
            .is_some_and(|pending| pending.destination == destination);
        if !destination_matches {
            return None;
        }
        pending_approvals.remove(approval_id)
    }
}

impl LarkChannel {
    /// HTTP callback server (legacy — requires a public endpoint).
    /// Use `listen()` (WS long-connection) for new deployments.
    pub async fn listen_http(
        &self,
        tx: tokio::sync::mpsc::Sender<ChannelMessage>,
    ) -> anyhow::Result<()> {
        if !lark_webhook_auth_configured(&self.verification_token, self.encrypt_key.as_deref()) {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "mode": "webhook",
                        "missing": "verification_token_or_encrypt_key"
                    })),
                "lark: webhook mode requires verification_token or encrypt_key"
            );
            return Err(anyhow::Error::msg(
                "webhook mode requires `verification_token` or `encrypt_key` to be set",
            ));
        }

        self.ensure_bot_open_id().await;
        let port = self.port.ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"mode": "webhook", "missing": "port"})),
                "lark: webhook mode requires port"
            );
            anyhow::Error::msg("webhook mode requires `port` to be set in [channels_config.lark]")
        })?;

        let state =
            LarkHttpAppState::new(self.verification_token.clone(), Arc::new(self.clone()), tx);
        let app = build_lark_http_router(state);

        let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"addr": addr})),
            "event callback server listening on"
        );

        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await?;

        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WS helper functions
// ─────────────────────────────────────────────────────────────────────────────

fn inferred_audio_filename(file_key: &str) -> String {
    const SUPPORTED_EXTENSIONS: &[&str] = &[".m4a", ".ogg", ".mp3", ".aac", ".wav"];
    let file_key_lower = file_key.to_lowercase();
    if SUPPORTED_EXTENSIONS
        .iter()
        .any(|ext| file_key_lower.ends_with(ext))
    {
        file_key.to_string()
    } else {
        "voice.m4a".to_string()
    }
}

/// Detect image MIME type from magic bytes, falling back to Content-Type header.
fn lark_detect_image_mime(content_type: Option<&str>, bytes: &[u8]) -> Option<String> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']) {
        return Some("image/png".to_string());
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg".to_string());
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif".to_string());
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".to_string());
    }
    if bytes.len() >= 2 && bytes.starts_with(b"BM") {
        return Some("image/bmp".to_string());
    }
    content_type
        .and_then(|ct| ct.split(';').next())
        .map(|ct| ct.trim().to_lowercase())
        .filter(|ct| ct.starts_with("image/"))
}

/// Pick the Lark `receive_id_type` query value from a recipient id's prefix.
/// Lark's send API requires `receive_id_type` to match the id kind, else it
/// rejects with error 230001 `invalid receive_id`. `oc_`→chat_id (group/DM
/// chat), `ou_`→open_id (per-app user id), `on_`→union_id, an id containing
/// `@`→email; anything else defaults to chat_id for back-compat with callers
/// that pass a bare chat id. Lets the agent direct-send a member by open_id
/// (from the roster) without first knowing their chat_id.
fn lark_receive_id_type_for(receive_id: &str) -> &'static str {
    if receive_id.starts_with("ou_") {
        "open_id"
    } else if receive_id.starts_with("on_") {
        "union_id"
    } else if receive_id.starts_with("oc_") {
        "chat_id"
    } else if receive_id.contains('@') {
        "email"
    } else {
        "chat_id"
    }
}

/// Check if a filename looks like a text file based on extension.
fn lark_is_text_filename(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "java"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "go"
            | "rb"
            | "sh"
            | "bash"
            | "zsh"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "xml"
            | "html"
            | "css"
            | "sql"
            | "csv"
            | "tsv"
            | "log"
            | "cfg"
            | "ini"
            | "conf"
            | "env"
            | "dockerfile"
            | "makefile"
    )
}

fn lark_inline_text_file_preview(text: Cow<'_, str>) -> String {
    if text.len() > LARK_TEXT_INLINE_MAX_BYTES {
        let end = text.floor_char_boundary(LARK_TEXT_INLINE_MAX_BYTES);
        format!("{}...\n[truncated]", text.get(..end).unwrap_or_default())
    } else {
        text.into_owned()
    }
}

struct ParsedPostContent {
    text: String,
    mentioned_open_ids: Vec<String>,
    attachments: Vec<PostAttachment>,
}

enum PendingInboundPayload {
    Ready(String),
    Post {
        text: String,
        attachments: Vec<PostAttachment>,
    },
    Image {
        image_key: String,
    },
    File {
        file_key: String,
        file_name: String,
    },
    Audio {
        content: String,
        manager: Arc<zeroclaw_providers::transcription::TranscriptionManager>,
    },
}

struct PendingInboundMessage {
    message_id: String,
    chat_id: String,
    sender_open_id: String,
    timestamp: u64,
    payload: PendingInboundPayload,
}

async fn run_inbound_worker(
    channel: LarkChannel,
    mut rx: tokio::sync::mpsc::Receiver<PendingInboundMessage>,
    tx: tokio::sync::mpsc::Sender<ChannelMessage>,
) {
    while let Some(pending) = rx.recv().await {
        let content = match pending.payload {
            PendingInboundPayload::Ready(text) => text,
            PendingInboundPayload::Post { text, attachments } => {
                channel
                    .resolve_post_content(&pending.message_id, text, attachments)
                    .await
            }
            PendingInboundPayload::Image { image_key } => {
                channel
                    .resolve_image_marker(&pending.message_id, &image_key)
                    .await
            }
            PendingInboundPayload::File {
                file_key,
                file_name,
            } => {
                channel
                    .resolve_file_content(&pending.message_id, &file_key, &file_name)
                    .await
            }
            PendingInboundPayload::Audio { content, manager } => {
                match channel
                    .try_transcribe_audio_message(&pending.message_id, &content, &manager)
                    .await
                {
                    Some(text) => text,
                    None => continue,
                }
            }
        };
        let content = content.trim().to_string();
        if content.is_empty() {
            continue;
        }
        let message = channel.build_inbound_channel_message(
            &pending.message_id,
            &pending.chat_id,
            &pending.sender_open_id,
            content,
            pending.timestamp,
        );
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!("WS: message in {}", message.reply_target)
        );
        if tx.send(message).await.is_err() {
            break;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PostAttachment {
    Image { image_key: String },
    File { file_key: String, file_name: String },
}

fn post_attachment_from_element(el: &serde_json::Value) -> Option<PostAttachment> {
    let tag = el.get("tag").and_then(|t| t.as_str()).unwrap_or("");
    let image_key = el
        .get("image_key")
        .and_then(|k| k.as_str())
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let file_key = el
        .get("file_key")
        .and_then(|k| k.as_str())
        .map(str::trim)
        .filter(|k| !k.is_empty());

    if tag != "img"
        && tag != "image"
        && let Some(file_key) = file_key
    {
        let file_name = el
            .get("file_name")
            .or_else(|| el.get("name"))
            .and_then(|n| n.as_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("unknown_file");
        return Some(PostAttachment::File {
            file_key: file_key.to_string(),
            file_name: file_name.to_string(),
        });
    }
    image_key.map(|image_key| PostAttachment::Image {
        image_key: image_key.to_string(),
    })
}

fn parse_post_content_details(content: &str) -> Option<ParsedPostContent> {
    let parsed = serde_json::from_str::<serde_json::Value>(content).ok()?;

    // Outbound post payloads wrap the body in a locale key
    // (`{"zh_cn":{"title":…,"content":[…]}}`); inbound events and the message
    // history API deliver the same body flat (`{"title":…,"content":[…]}`),
    // which is what a formatted list typed in the Feishu client looks like.
    // Accept both shapes.
    let locale = parsed
        .get("zh_cn")
        .or_else(|| parsed.get("en_us"))
        .or_else(|| {
            parsed
                .as_object()
                .filter(|body| body.contains_key("content") || body.contains_key("content_v2"))
                .map(|_| &parsed)
        })
        .or_else(|| {
            parsed
                .as_object()
                .and_then(|m| m.values().find(|v| v.is_object()))
        })?;

    let mut text = String::new();
    let mut mentioned_open_ids = Vec::new();
    let mut attachments = Vec::new();

    if let Some(title) = locale
        .get("title")
        .and_then(|t| t.as_str())
        .filter(|s| !s.is_empty())
    {
        text.push_str(title);
        text.push_str("\n\n");
    }

    if let Some(paragraphs) = locale
        .get("content")
        .or_else(|| locale.get("content_v2"))
        .and_then(|c| c.as_array())
    {
        for para in paragraphs {
            if let Some(elements) = para.as_array() {
                for el in elements {
                    match el.get("tag").and_then(|t| t.as_str()).unwrap_or("") {
                        "text" => {
                            if let Some(t) = el.get("text").and_then(|t| t.as_str()) {
                                text.push_str(t);
                            }
                        }
                        "a" => {
                            text.push_str(
                                el.get("text")
                                    .and_then(|t| t.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| el.get("href").and_then(|h| h.as_str()))
                                    .unwrap_or(""),
                            );
                        }
                        "at" => {
                            let n = el
                                .get("user_name")
                                .and_then(|n| n.as_str())
                                .or_else(|| el.get("user_id").and_then(|i| i.as_str()))
                                .unwrap_or("user");
                            text.push('@');
                            text.push_str(n);
                            if let Some(open_id) = el
                                .get("user_id")
                                .and_then(|i| i.as_str())
                                .map(str::trim)
                                .filter(|id| !id.is_empty())
                            {
                                mentioned_open_ids.push(open_id.to_string());
                            }
                        }
                        _ => {
                            if let Some(attachment) = post_attachment_from_element(el) {
                                attachments.push(attachment);
                            } else if let Some(t) = el.get("text").and_then(|t| t.as_str()) {
                                // Some Feishu rich-text tags (for example `md`) still carry
                                // useful human text in a `text` field. Keep that text instead
                                // of dropping the whole message as empty.
                                text.push_str(t);
                            }
                        }
                    }
                }
                text.push('\n');
            }
        }
    }

    let top_level_files = locale
        .get("files")
        .or_else(|| parsed.get("files"))
        .and_then(|files| files.as_array());
    if let Some(files) = top_level_files {
        for file in files {
            if file
                .get("is_folder")
                .and_then(|is_folder| is_folder.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let Some(file_key) = file
                .get("file_key")
                .and_then(|k| k.as_str())
                .map(str::trim)
                .filter(|k| !k.is_empty())
            else {
                continue;
            };
            let file_name = file
                .get("file_name")
                .or_else(|| file.get("name"))
                .and_then(|n| n.as_str())
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or("unknown_file");
            attachments.push(PostAttachment::File {
                file_key: file_key.to_string(),
                file_name: file_name.to_string(),
            });
        }
    }

    let result = text.trim().to_string();
    if result.is_empty() && attachments.is_empty() {
        None
    } else {
        Some(ParsedPostContent {
            text: result,
            mentioned_open_ids,
            attachments,
        })
    }
}

fn parse_list_content(content: &str) -> Option<String> {
    let parsed = serde_json::from_str::<serde_json::Value>(content).ok()?;

    // The top-level structure may contain an "items" array directly, or the
    // items might be under a "content" key.  Walk both shapes.
    let items = parsed
        .get("items")
        .and_then(|v| v.as_array())
        .or_else(|| parsed.get("content").and_then(|v| v.as_array()))?;

    let mut lines = Vec::new();
    collect_list_items(items, &mut lines, 0);

    let result = lines.join("\n").trim().to_string();
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// Recursively collect list item text.  Each item may itself contain nested
/// sub-lists via a `"children"` field.
fn collect_list_items(items: &[serde_json::Value], lines: &mut Vec<String>, depth: usize) {
    let indent = "  ".repeat(depth);
    for item in items {
        // Each item can be an array of inline elements, or an object with
        // "content" (inline elements array) and optional "children" (sub-items).
        let (inline_elements, children) = if let Some(arr) = item.as_array() {
            (arr.as_slice(), None)
        } else if let Some(obj) = item.as_object() {
            let inlines = obj
                .get("content")
                .and_then(|v| v.as_array())
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let kids = obj.get("children").and_then(|v| v.as_array());
            (inlines, kids)
        } else {
            continue;
        };

        let mut text = String::new();
        for el in inline_elements {
            // Handle flat inline elements or nested arrays of inline elements
            if let Some(inner_arr) = el.as_array() {
                for inner_el in inner_arr {
                    extract_inline_text(inner_el, &mut text);
                }
            } else {
                extract_inline_text(el, &mut text);
            }
        }

        let trimmed = text.trim();
        if !trimmed.is_empty() {
            lines.push(format!("{indent}- {trimmed}"));
        }

        if let Some(kids) = children {
            collect_list_items(kids, lines, depth + 1);
        }
    }
}

/// Extract text from a single Feishu inline element (text, link, at-mention).
fn extract_inline_text(el: &serde_json::Value, out: &mut String) {
    match el.get("tag").and_then(|t| t.as_str()).unwrap_or("") {
        "text" => {
            if let Some(t) = el.get("text").and_then(|t| t.as_str()) {
                out.push_str(t);
            }
        }
        "a" => {
            out.push_str(
                el.get("text")
                    .and_then(|t| t.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| el.get("href").and_then(|h| h.as_str()))
                    .unwrap_or(""),
            );
        }
        "at" => {
            let n = el
                .get("user_name")
                .and_then(|n| n.as_str())
                .or_else(|| el.get("user_id").and_then(|i| i.as_str()))
                .unwrap_or("user");
            out.push('@');
            out.push_str(n);
        }
        _ => {}
    }
}

/// Feishu/Lark text messages carry `@` mentions as `@_user_N` placeholders,
/// with the mentioned member's name in `message.mentions[]` under the same
/// `key`. Swap each placeholder back to `@name` so the agent sees what the
/// sender typed. Done in one left-to-right pass, longest key first, so
/// `@_user_1` never eats the prefix of `@_user_10` and a replaced name is not
/// rewritten again. A key whose name is missing or blank is still matched, but
/// copied through unchanged.
fn resolve_lark_mention_placeholders(text: &str, mentions: &[serde_json::Value]) -> String {
    let mut pairs: Vec<(&str, Option<&str>)> = mentions
        .iter()
        .filter_map(|mention| {
            let key = mention.get("key")?.as_str()?;
            let name = mention
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            (!key.is_empty()).then_some((key, name))
        })
        .collect();
    if pairs.iter().all(|(_, name)| name.is_none()) {
        return text.to_string();
    }
    pairs.sort_by_key(|(key, _)| std::cmp::Reverse(key.len()));

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'scan: while !rest.is_empty() {
        for (key, name) in &pairs {
            if let Some(after) = rest.strip_prefix(key) {
                match name {
                    Some(name) => {
                        out.push('@');
                        out.push_str(name);
                    }
                    None => out.push_str(key),
                }
                rest = after;
                continue 'scan;
            }
        }
        let mut chars = rest.chars();
        if let Some(ch) = chars.next() {
            out.push(ch);
        }
        rest = chars.as_str();
    }
    out
}

fn mention_matches_bot_open_id(mention: &serde_json::Value, bot_open_id: &str) -> bool {
    mention
        .pointer("/id/open_id")
        .or_else(|| mention.pointer("/open_id"))
        .and_then(|v| v.as_str())
        .is_some_and(|value| value == bot_open_id)
}

/// In group chats, only respond when the bot is explicitly @-mentioned.
fn should_respond_in_group(
    mention_only: bool,
    bot_open_id: Option<&str>,
    mentions: &[serde_json::Value],
    post_mentioned_open_ids: &[String],
) -> bool {
    if !mention_only {
        return true;
    }
    let Some(bot_open_id) = bot_open_id.filter(|id| !id.is_empty()) else {
        return false;
    };
    if mentions.is_empty() && post_mentioned_open_ids.is_empty() {
        return false;
    }
    mentions
        .iter()
        .any(|mention| mention_matches_bot_open_id(mention, bot_open_id))
        || post_mentioned_open_ids
            .iter()
            .any(|id| id.as_str() == bot_open_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, extract::State, http::StatusCode};

    #[tokio::test]
    async fn strict_approval_is_denied_before_registration() {
        let server = wiremock::MockServer::start().await;
        let mut channel = make_channel();
        channel.api_base_override = Some(server.uri());
        let request = zeroclaw_api::channel::ChannelApprovalRequest {
            tool_name: "session_prompt_set".into(),
            arguments_summary: "[FILE:report.txt]".into(),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: true,
        };
        assert!(
            channel
                .request_approval_attributed("chat", &request)
                .await
                .expect("strict denial")
                .is_none()
        );
        assert!(channel.pending_approvals.lock().await.is_empty());
        assert!(
            server
                .received_requests()
                .await
                .expect("HTTP requests")
                .is_empty()
        );
    }

    fn with_bot_open_id(ch: LarkChannel, bot_open_id: &str) -> LarkChannel {
        ch.set_resolved_bot_open_id(Some(bot_open_id.to_string()));
        ch
    }

    fn resolver_from(peers: Vec<String>) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        Arc::new(move || peers.clone())
    }

    fn make_channel_with_peers(peers: Vec<String>) -> LarkChannel {
        with_bot_open_id(
            LarkChannel::new(
                "cli_test_app_id".into(),
                "test_app_secret".into(),
                "test_verification_token".into(),
                None,
                "lark_test_alias",
                resolver_from(peers),
                true,
            ),
            "ou_bot",
        )
    }

    fn make_channel() -> LarkChannel {
        make_channel_with_peers(vec!["ou_testuser123".into()])
    }

    #[derive(Clone)]
    struct WsPostTestApiState {
        ws_url: String,
        resource_started: Arc<tokio::sync::Notify>,
        release_resource: Arc<tokio::sync::Notify>,
    }

    async fn ws_post_test_ws_endpoint(
        State(state): State<WsPostTestApiState>,
    ) -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({
            "code": 0,
            "data": {
                "URL": state.ws_url,
                "ClientConfig": { "PingInterval": 120 }
            }
        }))
    }

    async fn ws_post_test_token() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({
            "code": 0,
            "tenant_access_token": "test-tenant-token",
            "expire": 7200
        }))
    }

    async fn ws_post_test_slow_resource(
        State(state): State<WsPostTestApiState>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;

        state.resource_started.notify_one();
        state.release_resource.notified().await;
        (
            [(axum::http::header::CONTENT_TYPE, "image/png")],
            b"\x89PNG\r\n\x1a\npost-image".to_vec(),
        )
            .into_response()
    }

    fn ws_test_event_frame(message_id: &str, message_type: &str, content: &str) -> WsMsg {
        let payload = serde_json::to_vec(&serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": message_id,
                    "message_type": message_type,
                    "chat_type": "p2p",
                    "chat_id": "oc_ws_chat",
                    "mentions": [],
                    "content": content
                }
            }
        }))
        .unwrap();
        let frame = PbFrame {
            seq_id: 1,
            log_id: 0,
            service: 0,
            method: 1,
            headers: vec![
                PbHeader {
                    key: "type".into(),
                    value: "event".into(),
                },
                PbHeader {
                    key: "message_id".into(),
                    value: message_id.into(),
                },
                PbHeader {
                    key: "sum".into(),
                    value: "1".into(),
                },
                PbHeader {
                    key: "seq".into(),
                    value: "0".into(),
                },
            ],
            payload: Some(payload),
        };
        WsMsg::Binary(frame.encode_to_vec().into())
    }

    // The inbound fast-ack emoji must be resolved from the canonical live
    // config per message, not snapshotted at build time: publishing a new
    // revision has to change what the channel posts without a rebuild.
    #[test]
    fn fast_ack_emoji_resolver_reads_live_config() {
        use zeroclaw_config::live::LiveConfig;
        use zeroclaw_config::schema::Config;

        let live = LiveConfig::new(Config::default());
        let handle = live.handle();
        let ch = make_channel().with_ack_emoji_resolver({
            let handle = handle.clone();
            Arc::new(move || handle.read().channels.ack_reaction_in_progress.clone())
        });
        assert_eq!(ch.ack_emoji().as_deref(), Some("\u{1F440}"));

        let mut next = Config::default();
        next.channels.ack_reaction_in_progress = "\u{23F3}".to_string();
        let revision = live.next_revision().expect("allocate revision");
        live.publish(revision, next).expect("publish revision");
        assert_eq!(
            ch.ack_emoji().as_deref(),
            Some("\u{23F3}"),
            "the resolver must observe the newly published in-progress emoji"
        );

        // An empty resolved emoji disables the fast-ack entirely.
        let mut disabled = Config::default();
        disabled.channels.ack_reaction_in_progress = String::new();
        let revision = live.next_revision().expect("allocate revision");
        live.publish(revision, disabled).expect("publish revision");
        assert_eq!(ch.ack_emoji(), None);
    }

    // The inbound fast-ack records the emoji it posted per message, and the
    // orchestrator takes it back exactly once so cleanup withdraws the emoji
    // the channel added rather than one recomputed later.
    #[tokio::test]
    async fn inbound_ack_is_recorded_and_taken_once() {
        let ch = make_channel();
        let handle = zeroclaw_spawn::spawn!(async {});
        ch.record_inbound_ack_emoji("om_msg1", "\u{23F3}", handle);
        let ack = ch.take_inbound_ack("om_msg1").expect("recorded ack");
        assert_eq!(ack.emoji, "\u{23F3}");
        assert!(
            ack.completion.is_some(),
            "the add task must be handed back so cleanup can wait for it"
        );
        assert!(
            ch.take_inbound_ack("om_msg1").is_none(),
            "the entry is consumed once so a replay cannot withdraw twice"
        );
        assert!(ch.take_inbound_ack("om_missing").is_none());
    }

    // A record must survive however long its message waits in a queue: only the
    // count bound evicts, and then the oldest record goes first.
    #[tokio::test]
    async fn inbound_ack_records_are_bounded_by_count_not_age() {
        let ch = make_channel();
        for i in 0..INBOUND_ACK_CAPACITY {
            ch.record_inbound_ack_emoji(
                &format!("om_{i}"),
                "\u{23F3}",
                zeroclaw_spawn::spawn!(async {}),
            );
            if i == 0 {
                // Keep om_0 strictly the oldest record.
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(
            ch.take_inbound_ack("om_1").is_some(),
            "under the bound nothing is evicted"
        );
        ch.record_inbound_ack_emoji("om_1", "\u{23F3}", zeroclaw_spawn::spawn!(async {}));
        ch.record_inbound_ack_emoji("om_new", "\u{1F440}", zeroclaw_spawn::spawn!(async {}));
        assert!(
            ch.take_inbound_ack("om_0").is_none(),
            "the oldest record is evicted first"
        );
        assert!(ch.take_inbound_ack("om_2").is_some());
        assert_eq!(
            ch.take_inbound_ack("om_new").expect("newest kept").emoji,
            "\u{1F440}"
        );
    }

    // Taking the recorded acknowledgement must never wait for the channel's own
    // add: the reply path hands the pending task back instead of awaiting it, so
    // a stalled reaction endpoint cannot delay the answer.
    #[tokio::test]
    async fn take_inbound_ack_does_not_wait_for_the_add() {
        let ch = make_channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = zeroclaw_spawn::spawn!(async move {
            let _ = release_rx.await;
        });
        ch.record_inbound_ack_emoji("om_slow", "\u{1F440}", handle);
        let ack = tokio::time::timeout(Duration::from_millis(200), async {
            ch.take_inbound_ack("om_slow")
        })
        .await
        .expect("taking the acknowledgement must not wait for the pending add")
        .expect("recorded ack");
        assert_eq!(ack.emoji, "\u{1F440}");
        let _ = release_tx.send(());
        if let Some(handle) = ack.completion {
            let _ = handle.await;
        }
    }

    async fn post_lark_challenge(
        verification_token: &str,
        payload: serde_json::Value,
    ) -> (StatusCode, String) {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let state =
            LarkHttpAppState::new(verification_token.to_string(), Arc::new(make_channel()), tx);
        let response = handle_lark_http_event(
            State(state),
            axum::http::HeaderMap::new(),
            axum::body::Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn lark_url_verification_handler_rejects_invalid_tokens() {
        let invalid_challenges = [
            serde_json::json!({ "challenge": "abc" }),
            serde_json::json!({ "challenge": "abc", "token": null }),
            serde_json::json!({ "challenge": "abc", "token": 42 }),
            serde_json::json!({ "challenge": "abc", "token": "" }),
            serde_json::json!({ "challenge": "abc", "token": "wrong" }),
        ];

        for payload in invalid_challenges {
            let (status, body) = post_lark_challenge("test_verification_token", payload).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body, "invalid token");
        }

        let (status, body) = post_lark_challenge(
            "",
            serde_json::json!({ "challenge": "abc", "token": "test_verification_token" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, "invalid token");

        for payload in [
            serde_json::json!({ "challenge": null, "token": "test_verification_token" }),
            serde_json::json!({ "challenge": 42, "token": "test_verification_token" }),
        ] {
            let (status, body) = post_lark_challenge("test_verification_token", payload).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body, "invalid challenge");
        }
    }

    #[tokio::test]
    async fn lark_url_verification_handler_echoes_valid_challenge() {
        let (status, body) = post_lark_challenge(
            "test_verification_token",
            serde_json::json!({ "challenge": "abc", "token": "test_verification_token" }),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"challenge":"abc"}"#);
    }

    #[test]
    fn lark_url_verification_accepts_valid_token() {
        let configured = "test_verification_token";
        let payload = serde_json::json!({ "token": configured });
        assert!(verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_url_verification_rejects_wrong_token() {
        let configured = "test_verification_token";
        let payload = serde_json::json!({ "token": "wrong_token" });
        assert!(!verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_url_verification_rejects_missing_token() {
        let configured = "test_verification_token";
        let payload = serde_json::json!({ "challenge": "abc" });
        assert!(!verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_url_verification_rejects_null_token() {
        let configured = "test_verification_token";
        let payload = serde_json::json!({ "token": null });
        assert!(!verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_url_verification_rejects_non_string_token() {
        let configured = "test_verification_token";
        let payload = serde_json::json!({ "token": 12345 });
        assert!(!verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_url_verification_rejects_empty_token() {
        let configured = "test_verification_token";
        let payload = serde_json::json!({ "token": "" });
        assert!(!verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_url_verification_rejects_when_configured_token_empty() {
        let configured = "";
        let payload = serde_json::json!({ "token": "" });
        assert!(!verify_challenge_token(payload.get("token"), configured));
    }

    #[test]
    fn lark_channel_name() {
        let ch = make_channel();
        assert_eq!(ch.name(), "lark");
    }

    #[test]
    fn webhook_challenge_requires_matching_verification_token() {
        let payload = serde_json::json!({
            "challenge": "challenge-value",
            "header": { "token": "verification-token" }
        });
        let headers = axum::http::HeaderMap::new();

        assert!(verify_lark_webhook_request(
            "verification-token",
            None,
            &headers,
            br#"{"challenge":"challenge-value","header":{"token":"verification-token"}}"#,
            &payload,
        ));
        assert!(!verify_lark_webhook_request(
            "different-token",
            None,
            &headers,
            br#"{"challenge":"challenge-value","header":{"token":"verification-token"}}"#,
            &payload,
        ));
    }

    #[test]
    fn webhook_auth_configuration_accepts_encrypt_key_without_token() {
        assert!(lark_webhook_auth_configured("", Some("test_encrypt_key")));
        assert!(lark_webhook_auth_configured(
            "test_verification_token",
            None
        ));
        assert!(!lark_webhook_auth_configured("", Some("")));
        assert!(!lark_webhook_auth_configured("", None));
    }

    #[test]
    fn webhook_signature_matches_lark_encrypt_key_sha256_vector() {
        let body = br#"{"encrypt":"ciphertext"}"#;
        let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-lark-request-timestamp",
            axum::http::HeaderValue::from_static("1720000000"),
        );
        headers.insert(
            "x-lark-request-nonce",
            axum::http::HeaderValue::from_static("test-nonce"),
        );
        headers.insert(
            "x-lark-signature",
            axum::http::HeaderValue::from_static(
                "0ebf09778b90db3af9fcc6cb27780763dcec149271640bf39c1217ed20bd5a3f",
            ),
        );

        assert!(verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));

        headers.insert(
            "x-lark-signature",
            axum::http::HeaderValue::from_static(
                "1ebf09778b90db3af9fcc6cb27780763dcec149271640bf39c1217ed20bd5a3f",
            ),
        );
        assert!(!verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));
        assert!(!verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &axum::http::HeaderMap::new(),
            body,
            &payload,
        ));
    }

    #[test]
    fn webhook_signature_accepts_uppercase_hex_and_rejects_prefix_or_suffix_changes() {
        let body = br#"{"encrypt":"ciphertext"}"#;
        let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
        let valid = "0ebf09778b90db3af9fcc6cb27780763dcec149271640bf39c1217ed20bd5a3f";
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-lark-request-timestamp",
            axum::http::HeaderValue::from_static("1720000000"),
        );
        headers.insert(
            "x-lark-request-nonce",
            axum::http::HeaderValue::from_static("test-nonce"),
        );
        headers.insert(
            "x-lark-signature",
            axum::http::HeaderValue::from_static(
                "0EBF09778B90DB3AF9FCC6CB27780763DCEC149271640BF39C1217ED20BD5A3F",
            ),
        );
        assert!(verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));

        let mut prefix = valid.to_string();
        prefix.replace_range(0..1, "1");
        headers.insert(
            "x-lark-signature",
            axum::http::HeaderValue::from_str(&prefix).unwrap(),
        );
        assert!(!verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));

        let mut suffix = valid.to_string();
        suffix.replace_range(63..64, "0");
        headers.insert(
            "x-lark-signature",
            axum::http::HeaderValue::from_str(&suffix).unwrap(),
        );
        assert!(!verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));

        headers.insert(
            "x-lark-signature",
            axum::http::HeaderValue::from_static(
                "0ebf09778b90db3af9fcc6cb27780763dcec149271640bf39c1217ed20bd5a3",
            ),
        );
        assert!(!verify_lark_webhook_request(
            "",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));
        assert!(lark_signed_webhook_digest_eq(valid, valid));
        assert!(lark_signed_webhook_digest_eq(
            valid,
            "0EBF09778B90DB3AF9FCC6CB27780763DCEC149271640BF39C1217ED20BD5A3F"
        ));
        assert!(!lark_signed_webhook_digest_eq(valid, &prefix));
        assert!(!lark_signed_webhook_digest_eq(valid, &suffix));
        assert!(!lark_signed_webhook_digest_eq(
            valid,
            &valid[..valid.len() - 1]
        ));
        assert!(!lark_signed_webhook_digest_eq(valid, &format!("{valid}0")));
    }

    #[test]
    fn webhook_plaintext_event_uses_header_token_without_signature_headers() {
        let body = br#"{"header":{"token":"test_verification_token","event_type":"card.action.trigger"},"event":{}}"#;
        let payload: serde_json::Value = serde_json::from_slice(body).unwrap();
        let headers = axum::http::HeaderMap::new();

        assert!(verify_lark_webhook_request(
            "test_verification_token",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));
        assert!(!verify_lark_webhook_request(
            "different-token",
            Some("test_encrypt_key"),
            &headers,
            body,
            &payload,
        ));
    }

    #[test]
    fn lark_ws_activity_refreshes_heartbeat_watchdog() {
        assert!(should_refresh_last_recv(&WsMsg::Binary(
            vec![1, 2, 3].into()
        )));
        assert!(should_refresh_last_recv(&WsMsg::Ping(vec![9, 9].into())));
        assert!(should_refresh_last_recv(&WsMsg::Pong(vec![8, 8].into())));
    }

    #[test]
    fn lark_ws_non_activity_frames_do_not_refresh_heartbeat_watchdog() {
        assert!(!should_refresh_last_recv(&WsMsg::Text("hello".into())));
        assert!(!should_refresh_last_recv(&WsMsg::Close(None)));
    }

    #[test]
    fn lark_ws_fragments_reassemble_in_any_order() {
        let mut cache = HashMap::new();
        assert_eq!(
            reassemble_lark_ws_frame(&mut cache, "m1", "2", 1, Some(b"lo")),
            None
        );
        assert_eq!(
            reassemble_lark_ws_frame(&mut cache, "m1", "2", 0, Some(b"hel")),
            Some(b"hello".to_vec())
        );
        assert!(cache.is_empty());
        assert_eq!(
            reassemble_lark_ws_frame(&mut cache, "m2", "1", 0, Some(b"whole")),
            Some(b"whole".to_vec())
        );
    }

    #[test]
    fn lark_ws_fragment_count_over_the_cap_drops_the_frame() {
        let mut cache = HashMap::new();
        let max = MAX_LARK_WS_FRAGMENTS.to_string();
        for sum in [
            (MAX_LARK_WS_FRAGMENTS + 1).to_string(),
            usize::MAX.to_string(),
        ] {
            assert_eq!(
                reassemble_lark_ws_frame(&mut cache, "m1", &sum, 0, Some(b"part")),
                None,
                "sum={sum}"
            );
            assert!(cache.is_empty(), "sum={sum} must not allocate slots");
        }

        assert_eq!(
            reassemble_lark_ws_frame(&mut cache, "m1", &max, 0, Some(b"part")),
            None
        );
        assert_eq!(cache["m1"].0.len(), MAX_LARK_WS_FRAGMENTS);
    }

    #[test]
    fn lark_ws_fragment_count_is_checked_before_a_frame_counts_as_complete() {
        let mut cache = HashMap::new();
        let over = (MAX_LARK_WS_FRAGMENTS + 1).to_string();
        // An empty message id, or a sequence number past the count, used to
        // make the frame a complete payload before the count was looked at.
        for (msg_id, seq) in [
            ("", 0),
            ("m1", MAX_LARK_WS_FRAGMENTS + 1),
            ("m1", usize::MAX),
        ] {
            assert_eq!(
                reassemble_lark_ws_frame(&mut cache, msg_id, &over, seq, Some(b"{}")),
                None,
                "msg_id={msg_id:?} seq={seq}"
            );
        }
        assert!(cache.is_empty());

        // Within the cap those frames are still taken whole, as before.
        let max = MAX_LARK_WS_FRAGMENTS.to_string();
        for (msg_id, seq) in [("", 0), ("m1", MAX_LARK_WS_FRAGMENTS)] {
            assert_eq!(
                reassemble_lark_ws_frame(&mut cache, msg_id, &max, seq, Some(b"{}")),
                Some(b"{}".to_vec()),
                "msg_id={msg_id:?} seq={seq}"
            );
        }
        assert!(cache.is_empty());
    }

    #[test]
    fn lark_ws_malformed_fragment_count_drops_the_frame() {
        let mut cache = HashMap::new();
        for sum in ["abc", "-1", "1.5", " 2", "2 ", "18446744073709551616"] {
            assert_eq!(
                reassemble_lark_ws_frame(&mut cache, "m1", sum, 0, Some(b"{}")),
                None,
                "sum={sum:?}"
            );
        }
        assert!(cache.is_empty());
    }

    #[test]
    fn lark_ws_missing_fragment_count_means_one_whole_frame() {
        let mut cache = HashMap::new();
        for sum in ["", "0", "1"] {
            assert_eq!(
                reassemble_lark_ws_frame(&mut cache, "m1", sum, 0, Some(b"{}")),
                Some(b"{}".to_vec()),
                "sum={sum:?}"
            );
        }
        assert!(cache.is_empty());
    }

    #[test]
    fn lark_outgoing_media_kind_maps_shared_marker_kinds() {
        assert_eq!(
            LarkOutgoingMediaKind::from_marker_kind("image"),
            Some(LarkOutgoingMediaKind::Image)
        );
        assert_eq!(
            LarkOutgoingMediaKind::from_marker_kind("document"),
            Some(LarkOutgoingMediaKind::File {
                file_type: "stream"
            })
        );
        assert_eq!(
            LarkOutgoingMediaKind::from_marker_kind("video"),
            Some(LarkOutgoingMediaKind::File { file_type: "mp4" })
        );
        assert_eq!(
            LarkOutgoingMediaKind::from_marker_kind("voice"),
            Some(LarkOutgoingMediaKind::File { file_type: "opus" })
        );
        assert_eq!(LarkOutgoingMediaKind::from_marker_kind("embed"), None);
    }

    #[test]
    fn lark_marker_target_accepts_workspace_relative_file() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let file = workspace.path().join("image.png");
        std::fs::write(&file, b"png").expect("write file");

        let resolved =
            validate_lark_marker_target("image.png", Some(workspace.path())).expect("valid target");

        assert_eq!(resolved, file.canonicalize().expect("canonical file"));
    }

    #[test]
    fn lark_marker_target_rejects_workspace_escape() {
        let root = tempfile::tempdir().expect("tempdir");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory");
        let file = root.path().join("secret.txt");
        std::fs::write(&file, b"secret").expect("write outside file");

        for target in [file.to_str().expect("utf8 path"), "../missing.png"] {
            let err = validate_lark_marker_target(target, Some(&workspace))
                .expect_err("outside workspace must be refused");
            assert!(err.to_string().contains("outside workspace_dir"), "{err}");
        }
    }

    #[test]
    fn lark_marker_target_reports_missing_workspace_file() {
        let workspace = tempfile::tempdir().expect("workspace");
        let err = validate_lark_marker_target("missing.png", Some(workspace.path())).unwrap_err();

        assert!(err.to_string().contains("not found on disk"), "{err}");
    }

    #[test]
    fn lark_marker_target_rejects_url_schemes() {
        let workspace = tempfile::tempdir().expect("workspace");

        let err =
            validate_lark_marker_target("https://example.com/image.png", Some(workspace.path()))
                .expect_err("url target must be refused");

        assert!(
            err.to_string().contains("disallowed scheme"),
            "expected scheme error, got: {err}"
        );
    }

    #[test]
    fn lark_group_response_requires_matching_bot_mention_when_ids_available() {
        let mentions = vec![serde_json::json!({
            "id": { "open_id": "ou_other" }
        })];
        assert!(!should_respond_in_group(
            true,
            Some("ou_bot"),
            &mentions,
            &[]
        ));

        let mentions = vec![serde_json::json!({
            "id": { "open_id": "ou_bot" }
        })];
        assert!(should_respond_in_group(
            true,
            Some("ou_bot"),
            &mentions,
            &[]
        ));
    }

    #[test]
    fn lark_group_response_requires_resolved_open_id_when_mention_only_enabled() {
        let mentions = vec![serde_json::json!({
            "id": { "open_id": "ou_any" }
        })];
        assert!(!should_respond_in_group(true, None, &mentions, &[]));
    }

    #[test]
    fn lark_group_response_allows_post_mentions_for_bot_open_id() {
        assert!(should_respond_in_group(
            true,
            Some("ou_bot"),
            &[],
            &[String::from("ou_bot")]
        ));
    }

    #[test]
    fn lark_should_refresh_token_on_http_401() {
        let body = serde_json::json!({ "code": 0 });
        assert!(should_refresh_lark_tenant_token(
            reqwest::StatusCode::UNAUTHORIZED,
            &body
        ));
    }

    #[test]
    fn lark_should_refresh_token_on_body_code_99991663() {
        let body = serde_json::json!({
            "code": LARK_INVALID_ACCESS_TOKEN_CODE,
            "msg": "Invalid access token for authorization."
        });
        assert!(should_refresh_lark_tenant_token(
            reqwest::StatusCode::OK,
            &body
        ));
    }

    #[test]
    fn lark_should_not_refresh_token_on_success_body() {
        let body = serde_json::json!({ "code": 0, "msg": "ok" });
        assert!(!should_refresh_lark_tenant_token(
            reqwest::StatusCode::OK,
            &body
        ));
    }

    #[test]
    fn lark_extract_token_ttl_seconds_supports_expire_and_expires_in() {
        let body_expire = serde_json::json!({ "expire": 7200 });
        let body_expires_in = serde_json::json!({ "expires_in": 3600 });
        let body_missing = serde_json::json!({});
        assert_eq!(extract_lark_token_ttl_seconds(&body_expire), 7200);
        assert_eq!(extract_lark_token_ttl_seconds(&body_expires_in), 3600);
        assert_eq!(
            extract_lark_token_ttl_seconds(&body_missing),
            LARK_DEFAULT_TOKEN_TTL.as_secs()
        );
    }

    #[test]
    fn lark_next_token_refresh_deadline_reserves_refresh_skew() {
        let now = Instant::now();
        let regular = next_token_refresh_deadline(now, 7200);
        let short_ttl = next_token_refresh_deadline(now, 60);

        assert_eq!(regular.duration_since(now), Duration::from_secs(7080));
        assert_eq!(short_ttl.duration_since(now), Duration::from_secs(1));
    }

    #[test]
    fn lark_ensure_send_success_rejects_non_zero_code() {
        let ok = serde_json::json!({ "code": 0 });
        let bad = serde_json::json!({ "code": 12345, "msg": "bad request" });

        assert!(ensure_lark_send_success(reqwest::StatusCode::OK, &ok, "test").is_ok());
        assert!(ensure_lark_send_success(reqwest::StatusCode::OK, &bad, "test").is_err());
    }

    #[test]
    fn lark_user_allowed_exact() {
        let ch = make_channel();
        assert!(ch.is_user_allowed("ou_testuser123"));
        assert!(!ch.is_user_allowed("ou_other"));
    }

    #[test]
    fn lark_user_allowed_wildcard() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        assert!(ch.is_user_allowed("ou_anyone"));
    }

    #[test]
    fn lark_user_denied_empty() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec![]),
            true,
        );
        assert!(!ch.is_user_allowed("ou_anyone"));
    }

    #[tokio::test]
    async fn lark_parse_challenge() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "challenge": "abc123",
            "token": "test_verification_token",
            "type": "url_verification"
        });
        // Challenge payloads should not produce messages
        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_valid_text_message() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": {
                        "open_id": "ou_testuser123"
                    }
                },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"Hello ZeroClaw!\"}",
                    "chat_id": "oc_chat123",
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "Hello ZeroClaw!");
        assert_eq!(msgs[0].sender, "oc_chat123");
        assert_eq!(msgs[0].channel, "lark");
        assert_eq!(msgs[0].timestamp, 1_699_999_999);
    }

    #[tokio::test]
    async fn lark_parse_unauthorized_user() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_unauthorized" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"spam\"}",
                    "chat_id": "oc_chat",
                    "create_time": "1000"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_unsupported_message_type_skipped() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "sticker",
                    "content": "{}",
                    "chat_id": "oc_chat"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[test]
    fn parse_list_content_flat_items() {
        // Flat structure: items is an array of arrays of inline elements
        let content = r#"{"items":[[{"tag":"text","text":"first item"}],[{"tag":"text","text":"second item"}]]}"#;
        let result = parse_list_content(content).unwrap();
        assert_eq!(result, "- first item\n- second item");
    }

    #[test]
    fn parse_list_content_nested_children() {
        // Nested structure: items are objects with content + children
        let content = r#"{"items":[{"content":[[{"tag":"text","text":"parent"}]],"children":[{"content":[[{"tag":"text","text":"child"}]]}]}]}"#;
        let result = parse_list_content(content).unwrap();
        assert_eq!(result, "- parent\n  - child");
    }

    #[test]
    fn parse_list_content_with_links() {
        let content = r#"{"items":[[{"tag":"text","text":"see "},{"tag":"a","text":"docs","href":"https://example.com"}]]}"#;
        let result = parse_list_content(content).unwrap();
        assert_eq!(result, "- see docs");
    }

    #[test]
    fn parse_list_content_empty_returns_none() {
        let content = r#"{"items":[]}"#;
        assert!(parse_list_content(content).is_none());
    }

    #[test]
    fn parse_list_content_invalid_json_returns_none() {
        assert!(parse_list_content("not json").is_none());
    }

    #[tokio::test]
    async fn lark_parse_list_message_type() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "list",
                    "content": "{\"items\":[[{\"tag\":\"text\",\"text\":\"buy milk\"}],[{\"tag\":\"text\",\"text\":\"buy eggs\"}]]}",
                    "chat_id": "oc_chat",
                    "create_time": "1000"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].content.contains("buy milk"));
        assert!(msgs[0].content.contains("buy eggs"));
    }

    #[tokio::test]
    async fn lark_parse_image_missing_key_skipped() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "image",
                    "content": "{}",
                    "chat_id": "oc_chat"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_file_missing_key_skipped() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "file",
                    "content": "{}",
                    "chat_id": "oc_chat"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_empty_text_skipped() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"\"}",
                    "chat_id": "oc_chat"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_wrong_event_type() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.chat.disbanded_v1" },
            "event": {}
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_missing_sender() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}",
                    "chat_id": "oc_chat"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_unicode_message() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"Hello world 🌍\"}",
                    "chat_id": "oc_chat",
                    "create_time": "1000"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "Hello world 🌍");
    }

    #[tokio::test]
    async fn lark_parse_missing_event() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_invalid_content_json() {
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "not valid json",
                    "chat_id": "oc_chat"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[test]
    fn lark_config_serde() {
        use zeroclaw_config::schema::{LarkConfig, LarkReceiveMode};
        let lc = LarkConfig {
            ack_reaction_in_progress: None,
            ack_reaction_done: None,
            ack_reaction_error: None,
            enabled: true,
            app_id: "cli_app123".into(),
            app_secret: "secret456".into(),
            encrypt_key: None,
            verification_token: Some("vtoken789".into()),
            mention_only: false,
            use_feishu: false,
            receive_mode: LarkReceiveMode::default(),
            port: None,
            proxy_url: None,
            excluded_tools: vec![],
            approval_timeout_secs: 300,
            per_user_session: false,
            ack_reactions: None,
            stream_mode: StreamMode::default(),
            draft_update_interval_ms: 1000,
            max_image_bytes: None,
            max_file_bytes: None,
            max_audio_bytes: None,
        };
        let json = serde_json::to_string(&lc).unwrap();
        let parsed: LarkConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.app_id, "cli_app123");
        assert_eq!(parsed.app_secret, "secret456");
        assert_eq!(parsed.verification_token.as_deref(), Some("vtoken789"));
    }

    #[test]
    fn lark_config_toml_roundtrip() {
        use zeroclaw_config::schema::{LarkConfig, LarkReceiveMode};
        let lc = LarkConfig {
            ack_reaction_in_progress: None,
            ack_reaction_done: None,
            ack_reaction_error: None,
            enabled: true,
            app_id: "app".into(),
            app_secret: "secret".into(),
            encrypt_key: None,
            verification_token: Some("tok".into()),
            mention_only: false,
            use_feishu: false,
            receive_mode: LarkReceiveMode::Webhook,
            port: Some(9898),
            proxy_url: None,
            excluded_tools: vec![],
            approval_timeout_secs: 300,
            per_user_session: false,
            ack_reactions: None,
            stream_mode: StreamMode::default(),
            draft_update_interval_ms: 1000,
            max_image_bytes: None,
            max_file_bytes: None,
            max_audio_bytes: None,
        };
        let toml_str = toml::to_string(&lc).unwrap();
        let parsed: LarkConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.app_id, "app");
        assert_eq!(parsed.verification_token.as_deref(), Some("tok"));
    }

    #[test]
    fn lark_config_defaults_optional_fields() {
        use zeroclaw_config::schema::{LarkConfig, LarkReceiveMode};
        let json = r#"{"app_id":"a","app_secret":"s"}"#;
        let parsed: LarkConfig = serde_json::from_str(json).unwrap();
        assert!(parsed.verification_token.is_none());
        assert!(!parsed.mention_only);
        assert_eq!(parsed.receive_mode, LarkReceiveMode::Websocket);
        assert!(parsed.port.is_none());
    }

    #[test]
    fn lark_from_config_preserves_mode_and_region() {
        use zeroclaw_config::schema::{LarkConfig, LarkReceiveMode};

        let cfg = LarkConfig {
            ack_reaction_in_progress: None,
            ack_reaction_done: None,
            ack_reaction_error: None,
            enabled: true,
            app_id: "cli_app123".into(),
            app_secret: "secret456".into(),
            encrypt_key: Some("encrypt987".into()),
            verification_token: Some("vtoken789".into()),
            mention_only: false,
            use_feishu: false,
            receive_mode: LarkReceiveMode::Webhook,
            port: Some(9898),
            proxy_url: None,
            excluded_tools: vec![],
            approval_timeout_secs: 300,
            per_user_session: false,
            ack_reactions: None,
            stream_mode: StreamMode::default(),
            draft_update_interval_ms: 1000,
            max_image_bytes: None,
            max_file_bytes: None,
            max_audio_bytes: None,
        };

        let ch = LarkChannel::from_config(&cfg, "lark_test_alias", resolver_from(vec!["*".into()]));

        assert_eq!(ch.api_base(), LARK_BASE_URL);
        assert_eq!(ch.ws_base(), LARK_WS_BASE_URL);
        assert_eq!(ch.receive_mode, LarkReceiveMode::Webhook);
        assert_eq!(ch.port, Some(9898));
        assert_eq!(ch.encrypt_key.as_deref(), Some("encrypt987"));
    }

    #[test]
    fn lark_from_config_with_use_feishu_routes_to_feishu() {
        use zeroclaw_config::schema::{LarkConfig, LarkReceiveMode};

        let cfg = LarkConfig {
            ack_reaction_in_progress: None,
            ack_reaction_done: None,
            ack_reaction_error: None,
            enabled: true,
            app_id: "cli_feishu_app123".into(),
            app_secret: "secret456".into(),
            encrypt_key: None,
            verification_token: Some("vtoken789".into()),
            mention_only: false,
            use_feishu: true,
            receive_mode: LarkReceiveMode::Webhook,
            port: Some(9898),
            proxy_url: None,
            excluded_tools: vec![],
            approval_timeout_secs: 300,
            per_user_session: false,
            ack_reactions: None,
            stream_mode: StreamMode::default(),
            draft_update_interval_ms: 1000,
            max_image_bytes: None,
            max_file_bytes: None,
            max_audio_bytes: None,
        };

        let ch =
            LarkChannel::from_config(&cfg, "feishu_test_alias", resolver_from(vec!["*".into()]));

        assert_eq!(ch.api_base(), FEISHU_BASE_URL);
        assert_eq!(ch.ws_base(), FEISHU_WS_BASE_URL);
        assert_eq!(ch.name(), "lark");
    }

    #[test]
    fn lark_with_approval_timeout_secs_propagates_value() {
        use zeroclaw_config::schema::{LarkConfig, LarkReceiveMode};

        let cfg = LarkConfig {
            ack_reaction_in_progress: None,
            ack_reaction_done: None,
            ack_reaction_error: None,
            enabled: true,
            app_id: "cli_app123".into(),
            app_secret: "secret456".into(),
            encrypt_key: None,
            verification_token: Some("vtoken789".into()),
            mention_only: false,
            use_feishu: false,
            receive_mode: LarkReceiveMode::Websocket,
            port: None,
            proxy_url: None,
            excluded_tools: vec![],
            approval_timeout_secs: 456,
            per_user_session: false,
            ack_reactions: None,
            stream_mode: StreamMode::default(),
            draft_update_interval_ms: 1000,
            max_image_bytes: None,
            max_file_bytes: None,
            max_audio_bytes: None,
        };

        let ch = LarkChannel::from_config(&cfg, "lark_test_alias", resolver_from(vec!["*".into()]))
            .with_approval_timeout_secs(cfg.approval_timeout_secs);

        assert_eq!(ch.approval_timeout_secs, 456);
    }

    #[test]
    fn lark_with_per_user_session_propagates_value() {
        let ch_on = make_channel().with_per_user_session(true);
        assert!(ch_on.per_user_session);
        let ch_off = make_channel().with_per_user_session(false);
        assert!(!ch_off.per_user_session);
    }

    #[test]
    fn supports_draft_updates_reflects_stream_mode() {
        let off = make_channel();
        assert!(!off.supports_draft_updates());

        let partial = make_channel().with_streaming(StreamMode::Partial, 500);
        assert!(partial.supports_draft_updates());
    }

    #[tokio::test]
    async fn update_draft_rate_limits_within_interval() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-rate",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let patch_mock = Mock::given(method("PATCH"))
            .and(path_regex("/im/v1/messages/om_draft_rl"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "code": 0 })),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel().with_streaming(StreamMode::Partial, 5_000);
        ch.api_base_override = Some(server.uri());

        ch.update_draft("oc_chat1", "om_draft_rl", "first")
            .await
            .expect("first update_draft ok");
        ch.update_draft("oc_chat1", "om_draft_rl", "second")
            .await
            .expect("second update_draft ok");

        drop(patch_mock);
    }

    #[tokio::test]
    async fn update_draft_proceeds_after_interval() {
        use std::time::Duration as StdDuration;
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-proceed",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let patch_mock = Mock::given(method("PATCH"))
            .and(path_regex("/im/v1/messages/om_draft_go"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "code": 0 })),
            )
            .expect(2)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel().with_streaming(StreamMode::Partial, 50);
        ch.api_base_override = Some(server.uri());

        ch.update_draft("oc_chat1", "om_draft_go", "first")
            .await
            .expect("first update_draft ok");
        tokio::time::sleep(StdDuration::from_millis(80)).await;
        ch.update_draft("oc_chat1", "om_draft_go", "second")
            .await
            .expect("second update_draft ok");

        drop(patch_mock);
    }

    #[test]
    fn lark_resolve_sender_respects_per_user_session_flag() {
        let mut ch = make_channel();

        assert!(!ch.per_user_session);
        assert_eq!(ch.resolve_sender("oc_chat", Some("ou_user")), "oc_chat");
        assert_eq!(ch.resolve_sender("oc_chat", None), "oc_chat");
        assert_eq!(ch.resolve_sender("oc_chat", Some("")), "oc_chat");

        ch.per_user_session = true;
        assert_eq!(ch.resolve_sender("oc_chat", Some("ou_user")), "ou_user");
        assert_eq!(ch.resolve_sender("oc_chat", None), "oc_chat");
        assert_eq!(ch.resolve_sender("oc_chat", Some("")), "oc_chat");
    }

    #[tokio::test]
    async fn lark_parse_fallback_sender_to_open_id() {
        // When chat_id is missing, sender should fall back to open_id
        let ch = LarkChannel::new(
            "id".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            true,
        );
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}",
                    "create_time": "1000"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].sender, "ou_user");
    }

    #[tokio::test]
    async fn lark_parse_group_message_requires_bot_mention_when_enabled() {
        let ch = with_bot_open_id(
            LarkChannel::new(
                "cli_app123".into(),
                "secret".into(),
                "token".into(),
                None,
                "lark_test_alias",
                resolver_from(vec!["*".into()]),
                true,
            ),
            "ou_bot_123",
        );

        let no_mention_payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}",
                    "chat_type": "group",
                    "chat_id": "oc_chat",
                    "mentions": []
                }
            }
        });
        assert!(ch.parse_event_payload(&no_mention_payload).await.is_empty());

        let wrong_mention_payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}",
                    "chat_type": "group",
                    "chat_id": "oc_chat",
                    "mentions": [{ "id": { "open_id": "ou_other" } }]
                }
            }
        });
        assert!(
            ch.parse_event_payload(&wrong_mention_payload)
                .await
                .is_empty()
        );

        let bot_mention_payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}",
                    "chat_type": "group",
                    "chat_id": "oc_chat",
                    "mentions": [{ "id": { "open_id": "ou_bot_123" } }]
                }
            }
        });
        assert_eq!(ch.parse_event_payload(&bot_mention_payload).await.len(), 1);
    }

    #[tokio::test]
    async fn lark_parse_text_message_resolves_mention_placeholders() {
        let ch = with_bot_open_id(
            LarkChannel::new(
                "cli_app123".into(),
                "secret".into(),
                "token".into(),
                None,
                "lark_test_alias",
                resolver_from(vec!["*".into()]),
                true,
            ),
            "ou_bot_123",
        );

        // Feishu puts `@_user_N` placeholders in text content and the real
        // names in `message.mentions[].key/name`.
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"@_user_1 ask @_user_10 about @_user_2\"}",
                    "chat_type": "group",
                    "chat_id": "oc_chat",
                    "mentions": [
                        { "key": "@_user_1", "id": { "open_id": "ou_bot_123" }, "name": "Bot" },
                        { "key": "@_user_2", "id": { "open_id": "ou_bob" }, "name": "Bob" },
                        { "key": "@_user_10", "id": { "open_id": "ou_tom" }, "name": "Tom" }
                    ]
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "@Bot ask @Tom about @Bob");
    }

    #[test]
    fn lark_mention_placeholders_are_replaced_in_one_pass() {
        let mentions = vec![
            serde_json::json!({ "key": "@_user_1", "name": "@_user_2" }),
            serde_json::json!({ "key": "@_user_2", "name": "Bob" }),
            serde_json::json!({ "key": "@_user_3" }),
        ];
        assert_eq!(
            resolve_lark_mention_placeholders("@_user_1 @_user_2 @_user_3 @_all", &mentions),
            "@@_user_2 @Bob @_user_3 @_all"
        );
        assert_eq!(resolve_lark_mention_placeholders("hi 你好", &[]), "hi 你好");
    }

    #[test]
    fn lark_nameless_longer_mention_key_is_kept_intact() {
        let mentions = vec![
            serde_json::json!({ "key": "@_user_1", "name": "Bot" }),
            serde_json::json!({ "key": "@_user_10" }),
            serde_json::json!({ "key": "@_user_11", "name": "  " }),
        ];
        assert_eq!(
            resolve_lark_mention_placeholders("@_user_1 ask @_user_10 and @_user_11", &mentions),
            "@Bot ask @_user_10 and @_user_11"
        );
    }

    #[tokio::test]
    async fn lark_parse_group_post_message_accepts_at_when_top_level_mentions_empty() {
        let ch = with_bot_open_id(
            LarkChannel::new(
                "cli_app123".into(),
                "secret".into(),
                "token".into(),
                None,
                "lark_test_alias",
                resolver_from(vec!["*".into()]),
                true,
            ),
            "ou_bot_123",
        );

        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "post",
                    "chat_type": "group",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"zh_cn\":{\"title\":\"\",\"content\":[[{\"tag\":\"at\",\"user_id\":\"ou_bot_123\",\"user_name\":\"Bot\"},{\"tag\":\"text\",\"text\":\" hi\"}]]}}"
                }
            }
        });

        assert_eq!(ch.parse_event_payload(&payload).await.len(), 1);
    }

    #[tokio::test]
    async fn lark_parse_post_message_accepts_md_tag_text_content() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"zh_cn\":{\"title\":\"\",\"content\":[[{\"tag\":\"md\",\"text\":\"* 1\\n* 2\"}]]}}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "* 1\n* 2");
    }

    /// Feishu delivers inbound rich-text (`post`) content in the flat
    /// `{"title":…,"content":[…]}` shape, while *sending* a post wraps the body
    /// in a locale key (`{"zh_cn":{…}}`). Formatted lists typed in the client
    /// arrive as this flat shape (the bullet marker is plain text inside the
    /// first element), so a parser that only understands the locale-wrapped
    /// shape drops the message without replying.
    #[tokio::test]
    async fn lark_parse_post_message_accepts_flat_inbound_content() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"- \",\"style\":[]},{\"tag\":\"text\",\"text\":\"你好\",\"style\":[]}]],\"content_v2\":[[{\"tag\":\"text\",\"text\":\"- \",\"style\":[]},{\"tag\":\"text\",\"text\":\"你好\",\"style\":[]}]]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "- 你好");
    }

    /// A flat inbound post that carries only the `content_v2` alias must still
    /// become message text.
    ///
    /// The captured payload above ships `content` and `content_v2` with the
    /// same array, so it exercises neither the alias key in the flat-shape
    /// check nor the `content_v2` fallback: removing both would leave it
    /// passing. This payload carries the alias alone.
    #[tokio::test]
    async fn lark_parse_post_message_accepts_flat_content_v2_alias() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content_v2\":[[{\"tag\":\"text\",\"text\":\"- \",\"style\":[]},{\"tag\":\"text\",\"text\":\"你好\",\"style\":[]}]]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "- 你好");
    }

    #[test]
    fn lark_parse_post_collects_image_and_file_attachments_in_order() {
        let content = r#"{"title":"Caption","content":[[{"tag":"text","text":"look"}],[{"tag":"img","image_key":"img_v3_post","width":156,"height":84}],[{"tag":"media","file_key":"file_v2_post","file_name":"report.txt"}]],"content_v2":[[{"tag":"text","text":"look"}],[{"tag":"img","image_key":"img_v3_post","width":156,"height":84}],[{"tag":"media","file_key":"file_v2_post","file_name":"report.txt"}]]}"#;

        let details = parse_post_content_details(content).expect("post should parse");
        assert_eq!(details.text, "Caption\n\nlook");
        assert_eq!(
            details.attachments,
            vec![
                PostAttachment::Image {
                    image_key: "img_v3_post".to_string()
                },
                PostAttachment::File {
                    file_key: "file_v2_post".to_string(),
                    file_name: "report.txt".to_string()
                }
            ]
        );
    }

    #[test]
    fn lark_parse_post_file_element_and_image_only_body() {
        let content = r#"{"title":"","content":[[{"tag":"file","file_key":"file_v2_key","file_name":"notes.md"}]]}"#;
        let details =
            parse_post_content_details(content).expect("image/file-only post should parse");
        assert_eq!(details.text, "");
        assert_eq!(
            details.attachments,
            vec![PostAttachment::File {
                file_key: "file_v2_key".to_string(),
                file_name: "notes.md".to_string()
            }]
        );
    }

    #[test]
    fn lark_parse_post_collects_top_level_files_and_skips_folders() {
        let content = r#"{"title":"","content":[[{"tag":"text","text":"see attached"}]],"files":[{"file_key":"file_v3_notice","file_name":"notice.pdf","is_folder":false},{"file_key":"folder_v3_key","file_name":"Folder","is_folder":true}]}"#;
        let details = parse_post_content_details(content).expect("post with files should parse");
        assert_eq!(details.text, "see attached");
        assert_eq!(
            details.attachments,
            vec![PostAttachment::File {
                file_key: "file_v3_notice".to_string(),
                file_name: "notice.pdf".to_string()
            }]
        );

        let files_only = r#"{"title":"","content":[],"files":[{"file_key":"file_v3_only","file_name":"only.pdf"}]}"#;
        let details = parse_post_content_details(files_only).expect("files-only post should parse");
        assert_eq!(details.text, "");
        assert_eq!(
            details.attachments,
            vec![PostAttachment::File {
                file_key: "file_v3_only".to_string(),
                file_name: "only.pdf".to_string()
            }]
        );
    }

    #[tokio::test]
    async fn lark_parse_post_message_downloads_image_and_keeps_caption() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        let png = b"\x89PNG\r\n\x1a\npost-image".to_vec();
        Mock::given(method("GET"))
            .and(path("/im/v1/messages/om_post_image/resources/img_v3_post"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(png.clone()),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_post_image",
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"what is in this?\",\"style\":[]}],[{\"tag\":\"img\",\"image_key\":\"img_v3_post\",\"width\":156,\"height\":84}]],\"content_v2\":[[{\"tag\":\"text\",\"text\":\"what is in this?\",\"style\":[]}],[{\"tag\":\"img\",\"image_key\":\"img_v3_post\",\"width\":156,\"height\":84}]]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        assert_eq!(
            msgs[0].content,
            format!("what is in this?\n[IMAGE:data:image/png;base64,{encoded}]")
        );
    }

    #[tokio::test]
    async fn lark_parse_post_message_downloads_file_and_keeps_caption() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/im/v1/messages/om_post_file/resources/file_v2_post"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain")
                    .set_body_bytes(b"hello from file".to_vec()),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_post_file",
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"summarize this\",\"style\":[]}]],\"files\":[{\"file_key\":\"file_v2_post\",\"file_name\":\"notes.txt\",\"is_folder\":false}]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].content,
            "summarize this\n[FILE:notes.txt]\n```txt\nhello from file\n```"
        );
    }

    #[tokio::test]
    async fn lark_post_attachments_over_size_caps_use_existing_fallbacks() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        let oversized_image = LARK_IMAGE_MAX_BYTES + 1;
        let oversized_file = LARK_FILE_MAX_BYTES + 1;
        Mock::given(method("GET"))
            .and(path(
                "/im/v1/messages/om_post_oversize/resources/img_post_big",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(vec![0u8; oversized_image]),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/im/v1/messages/om_post_oversize/resources/file_post_big",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/pdf")
                    .set_body_bytes(vec![0u8; oversized_file]),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_post_oversize",
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"check sizes\",\"style\":[]}],[{\"tag\":\"img\",\"image_key\":\"img_post_big\"}]],\"files\":[{\"file_key\":\"file_post_big\",\"file_name\":\"huge.pdf\",\"is_folder\":false}]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].content,
            format!(
                "check sizes\n[IMAGE:img_post_big | download failed]\n[ATTACHMENT:huge.pdf | size={oversized_file} bytes | too large to inline]"
            )
        );
    }

    #[tokio::test]
    async fn lark_ignored_group_post_does_not_download_attachments_before_mention_gate() {
        use wiremock::MockServer;

        let mock_server = MockServer::start().await;
        let mut ch = make_channel_with_peers(vec!["ou_testuser123".into()]);
        ch.api_base_override = Some(mock_server.uri());
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_group_post_image",
                    "message_type": "post",
                    "chat_type": "group",
                    "chat_id": "oc_group_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"no bot mention\",\"style\":[]}],[{\"tag\":\"img\",\"image_key\":\"img_v3_group_post\",\"width\":156,\"height\":84}]],\"files\":[{\"file_key\":\"file_v3_group_post\",\"file_name\":\"ignored.pdf\",\"is_folder\":false}]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
        let requests = mock_server
            .received_requests()
            .await
            .expect("mock server should record requests");
        assert!(
            requests.is_empty(),
            "ignored group post must not download attachments or fetch a token: {requests:?}"
        );
    }

    #[tokio::test]
    async fn lark_prepare_post_content_skips_ignored_group_before_file_download() {
        use wiremock::MockServer;

        let mock_server = MockServer::start().await;
        let mut ch = make_channel_with_peers(vec!["ou_testuser123".into()]);
        ch.api_base_override = Some(mock_server.uri());
        let content = "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"no bot mention\",\"style\":[]}]],\"files\":[{\"file_key\":\"file_v3_group_post\",\"file_name\":\"ignored.pdf\",\"is_folder\":false}]}";

        let result = ch
            .prepare_post_content("om_group_post_file", content, "group", &[])
            .await;
        assert!(result.is_none());
        let requests = mock_server
            .received_requests()
            .await
            .expect("mock server should record requests");
        assert!(
            requests.is_empty(),
            "shared post preparation must gate before downloading files: {requests:?}"
        );
    }

    #[tokio::test]
    async fn lark_ws_event_loop_acks_later_event_while_post_attachment_download_is_blocked() {
        use axum::routing::{get, post};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio::time::{Duration, timeout};

        let resource_started = Arc::new(Notify::new());
        let release_resource = Arc::new(Notify::new());
        let close_ws = Arc::new(Notify::new());

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let state = WsPostTestApiState {
            ws_url: format!("ws://{ws_addr}/ws"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            resource_started: resource_started.clone(),
            release_resource: release_resource.clone(),
        };
        let app = axum::Router::new()
            .route("/callback/ws/endpoint", post(ws_post_test_ws_endpoint))
            .route(
                "/auth/v3/tenant_access_token/internal",
                post(ws_post_test_token),
            )
            .route(
                "/im/v1/messages/om_ws_post_slow/resources/img_ws_slow",
                get(ws_post_test_slow_resource),
            )
            .with_state(state);
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_task = zeroclaw_spawn::spawn!(async move {
            axum::serve(api_listener, app).await.unwrap();
        });

        let mut ch = make_channel();
        ch.api_base_override = Some(format!("http://{api_addr}"));
        ch.ack_reactions = false;

        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let close_ws_task = close_ws.clone();
        let ws_task = zeroclaw_spawn::spawn!(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let event_frame = |message_id: &str, event: serde_json::Value| {
                let payload = serde_json::to_vec(&serde_json::json!({
                    "header": { "event_type": "im.message.receive_v1" },
                    "event": event,
                }))
                .unwrap();
                let frame = PbFrame {
                    seq_id: 1,
                    log_id: 0,
                    service: 0,
                    method: 1,
                    headers: vec![
                        PbHeader {
                            key: "type".into(),
                            value: "event".into(),
                        },
                        PbHeader {
                            key: "message_id".into(),
                            value: message_id.into(),
                        },
                        PbHeader {
                            key: "sum".into(),
                            value: "1".into(),
                        },
                        PbHeader {
                            key: "seq".into(),
                            value: "0".into(),
                        },
                    ],
                    payload: Some(payload),
                };
                WsMsg::Binary(frame.encode_to_vec().into())
            };

            let post_content = r#"{"title":"","content":[[{"tag":"text","text":"caption","style":[]}],[{"tag":"img","image_key":"img_ws_slow","width":156,"height":84}]]}"#;
            ws.send(event_frame(
                "om_ws_post_slow",
                serde_json::json!({
                    "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                    "message": {
                        "message_id": "om_ws_post_slow",
                        "message_type": "post",
                        "chat_type": "p2p",
                        "chat_id": "oc_ws_chat",
                        "mentions": [],
                        "content": post_content
                    }
                }),
            ))
            .await
            .unwrap();

            // Wait until the worker is actually blocked inside the attachment
            // download before sending the second event.
            timeout(Duration::from_secs(2), resource_started.notified())
                .await
                .expect("post attachment download should start");

            ws.send(event_frame(
                "om_ws_text_after",
                serde_json::json!({
                    "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                    "message": {
                        "message_id": "om_ws_text_after",
                        "message_type": "text",
                        "chat_type": "p2p",
                        "chat_id": "oc_ws_chat",
                        "mentions": [],
                        "content": "{\"text\":\"after\"}"
                    }
                }),
            ))
            .await
            .unwrap();

            let acked_before_release = timeout(Duration::from_secs(1), async {
                loop {
                    let msg = ws
                        .next()
                        .await
                        .expect("ws should stay open")
                        .expect("ws frame should decode");
                    let WsMsg::Binary(bytes) = msg else {
                        continue;
                    };
                    let frame = PbFrame::decode(&bytes[..]).expect("client frame should decode");
                    if frame.method == 1
                        && frame.header_value("biz_rt") == "0"
                        && frame.header_value("message_id") == "om_ws_text_after"
                    {
                        break;
                    }
                }
            })
            .await
            .is_ok();

            release_resource.notify_one();
            let _ = ack_tx.send(acked_before_release);
            let _ = close_ws_task.notified().await;
        });

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let listen_ch = ch.clone();
        let listen_task = zeroclaw_spawn::spawn!(async move { listen_ch.listen_ws(tx).await });

        let acked_before_release = timeout(Duration::from_secs(2), ack_rx)
            .await
            .expect("ack wait should report")
            .expect("ack task should send result");
        assert!(
            acked_before_release,
            "later WS event must be acknowledged while a post attachment download is pending"
        );

        let first = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("post message should be emitted")
            .expect("channel should be open");
        let second = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("later text message should be emitted")
            .expect("channel should be open");

        let png = b"\x89PNG\r\n\x1a\npost-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        assert_eq!(first.id, "om_ws_post_slow");
        assert_eq!(
            first.content,
            format!("caption\n[IMAGE:data:image/png;base64,{encoded}]")
        );
        assert_eq!(second.id, "om_ws_text_after");
        assert_eq!(second.content, "after");

        close_ws.notify_one();
        let _ = timeout(Duration::from_secs(2), ws_task).await;
        listen_task.abort();
        api_task.abort();
    }

    #[tokio::test]
    async fn lark_ws_socket_close_drains_accepted_messages_before_reconnect() {
        use axum::routing::{get, post};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio::time::{Duration, timeout};

        let resource_started = Arc::new(Notify::new());
        let release_resource = Arc::new(Notify::new());
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let state = WsPostTestApiState {
            ws_url: format!("ws://{ws_addr}/ws"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            resource_started: resource_started.clone(),
            release_resource: release_resource.clone(),
        };
        let app = axum::Router::new()
            .route("/callback/ws/endpoint", post(ws_post_test_ws_endpoint))
            .route(
                "/auth/v3/tenant_access_token/internal",
                post(ws_post_test_token),
            )
            .route(
                "/im/v1/messages/om_ws_close_post/resources/img_ws_close",
                get(ws_post_test_slow_resource),
            )
            .with_state(state);
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_task = zeroclaw_spawn::spawn!(async move {
            axum::serve(api_listener, app).await.unwrap();
        });

        let mut ch = make_channel();
        ch.api_base_override = Some(format!("http://{api_addr}"));
        ch.ack_reactions = false;

        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let ws_task = zeroclaw_spawn::spawn!(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let post_content = r#"{"title":"","content":[[{"tag":"text","text":"caption","style":[]}],[{"tag":"img","image_key":"img_ws_close","width":156,"height":84}]]}"#;
            ws.send(ws_test_event_frame(
                "om_ws_close_post",
                "post",
                post_content,
            ))
            .await
            .unwrap();
            timeout(Duration::from_secs(2), resource_started.notified())
                .await
                .expect("post attachment download should start");
            ws.send(ws_test_event_frame(
                "om_ws_close_text",
                "text",
                "{\"text\":\"queued\"}",
            ))
            .await
            .unwrap();

            let mut acked_post = false;
            let mut acked_text = false;
            timeout(Duration::from_secs(2), async {
                while !(acked_post && acked_text) {
                    let msg = ws.next().await.unwrap().unwrap();
                    let WsMsg::Binary(bytes) = msg else {
                        continue;
                    };
                    let frame = PbFrame::decode(&bytes[..]).unwrap();
                    if frame.method == 1 && frame.header_value("biz_rt") == "0" {
                        match frame.header_value("message_id") {
                            "om_ws_close_post" => acked_post = true,
                            "om_ws_close_text" => acked_text = true,
                            _ => {}
                        }
                    }
                }
            })
            .await
            .expect("both events should be acknowledged before socket close");
            let _ = closed_tx.send(());
            drop(ws);
        });

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let listen_ch = ch.clone();
        let mut listen_task = zeroclaw_spawn::spawn!(async move { listen_ch.listen_ws(tx).await });

        let _ = timeout(Duration::from_secs(2), closed_rx)
            .await
            .expect("socket close should be signalled");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !listen_task.is_finished(),
            "listen_ws must drain accepted work before returning for reconnect"
        );

        release_resource.notify_one();
        let first = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("post message should be delivered after socket close")
            .expect("channel should be open");
        let second = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("queued text should be delivered after socket close")
            .expect("channel should be open");
        let png = b"\x89PNG\r\n\x1a\npost-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        assert_eq!(first.id, "om_ws_close_post");
        assert_eq!(
            first.content,
            format!("caption\n[IMAGE:data:image/png;base64,{encoded}]")
        );
        assert_eq!(second.id, "om_ws_close_text");
        assert_eq!(second.content, "queued");

        let listen_result = timeout(Duration::from_secs(2), &mut listen_task)
            .await
            .expect("listen_ws should return after draining")
            .expect("listen task should not panic");
        assert!(listen_result.is_ok());
        let _ = timeout(Duration::from_secs(2), ws_task).await;
        api_task.abort();
    }

    #[tokio::test]
    async fn lark_ws_full_queue_withholds_ack_and_accepts_retry() {
        use axum::routing::{get, post};
        use std::collections::HashSet;
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio::time::{Duration, timeout};

        let resource_started = Arc::new(Notify::new());
        let release_resource = Arc::new(Notify::new());
        let retry_now = Arc::new(Notify::new());
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let state = WsPostTestApiState {
            ws_url: format!("ws://{ws_addr}/ws"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            resource_started: resource_started.clone(),
            release_resource: release_resource.clone(),
        };
        let app = axum::Router::new()
            .route("/callback/ws/endpoint", post(ws_post_test_ws_endpoint))
            .route(
                "/auth/v3/tenant_access_token/internal",
                post(ws_post_test_token),
            )
            .route(
                "/im/v1/messages/om_ws_full_post/resources/img_ws_full",
                get(ws_post_test_slow_resource),
            )
            .with_state(state);
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_task = zeroclaw_spawn::spawn!(async move {
            axum::serve(api_listener, app).await.unwrap();
        });

        let mut ch = make_channel();
        ch.api_base_override = Some(format!("http://{api_addr}"));
        ch.ack_reactions = false;

        let (overflow_ack_tx, overflow_ack_rx) = tokio::sync::oneshot::channel();
        let retry_notify = retry_now.clone();
        let ws_task = zeroclaw_spawn::spawn!(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let post_content = r#"{"title":"","content":[[{"tag":"text","text":"caption","style":[]}],[{"tag":"img","image_key":"img_ws_full","width":156,"height":84}]]}"#;
            ws.send(ws_test_event_frame("om_ws_full_post", "post", post_content))
                .await
                .unwrap();
            timeout(Duration::from_secs(2), resource_started.notified())
                .await
                .expect("post attachment download should start");
            for i in 0..LARK_INBOUND_QUEUE_CAPACITY {
                ws.send(ws_test_event_frame(
                    &format!("om_ws_fill_{i}"),
                    "text",
                    &format!("{{\"text\":\"fill-{i}\"}}"),
                ))
                .await
                .unwrap();
            }
            ws.send(ws_test_event_frame(
                "om_ws_overflow",
                "text",
                "{\"text\":\"overflow\"}",
            ))
            .await
            .unwrap();

            let mut expected: HashSet<String> = (0..LARK_INBOUND_QUEUE_CAPACITY)
                .map(|i| format!("om_ws_fill_{i}"))
                .collect();
            expected.insert("om_ws_full_post".into());
            timeout(Duration::from_secs(2), async {
                while !expected.is_empty() {
                    let msg = ws.next().await.unwrap().unwrap();
                    let WsMsg::Binary(bytes) = msg else {
                        continue;
                    };
                    let frame = PbFrame::decode(&bytes[..]).unwrap();
                    if frame.method == 1 && frame.header_value("biz_rt") == "0" {
                        expected.remove(frame.header_value("message_id"));
                    }
                }
            })
            .await
            .expect("accepted queue entries should be acknowledged");

            let overflow_acked_while_full = timeout(Duration::from_millis(150), async {
                loop {
                    let msg = ws
                        .next()
                        .await
                        .expect("ws should stay open")
                        .expect("frame");
                    let WsMsg::Binary(bytes) = msg else {
                        continue;
                    };
                    let frame = PbFrame::decode(&bytes[..]).unwrap();
                    if frame.method == 1
                        && frame.header_value("biz_rt") == "0"
                        && frame.header_value("message_id") == "om_ws_overflow"
                    {
                        return true;
                    }
                }
            })
            .await
            .unwrap_or(false);

            release_resource.notify_one();
            let _ = overflow_ack_tx.send(overflow_acked_while_full);
            retry_notify.notified().await;
            ws.send(ws_test_event_frame(
                "om_ws_overflow",
                "text",
                "{\"text\":\"overflow\"}",
            ))
            .await
            .unwrap();
            timeout(Duration::from_secs(2), async {
                loop {
                    let msg = ws
                        .next()
                        .await
                        .expect("ws should stay open")
                        .expect("frame");
                    let WsMsg::Binary(bytes) = msg else {
                        continue;
                    };
                    let frame = PbFrame::decode(&bytes[..]).unwrap();
                    if frame.method == 1
                        && frame.header_value("biz_rt") == "0"
                        && frame.header_value("message_id") == "om_ws_overflow"
                    {
                        break;
                    }
                }
            })
            .await
            .expect("retried overflow event should be acknowledged");
        });

        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let listen_ch = ch.clone();
        let listen_task = zeroclaw_spawn::spawn!(async move { listen_ch.listen_ws(tx).await });

        let overflow_acked_while_full = timeout(Duration::from_secs(2), overflow_ack_rx)
            .await
            .expect("overflow check should report")
            .expect("overflow task should send result");
        assert!(
            !overflow_acked_while_full,
            "a full queue must withhold the ack so Feishu retries the event"
        );

        let mut received = Vec::new();
        for _ in 0..=LARK_INBOUND_QUEUE_CAPACITY {
            received.push(
                timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .expect("accepted message should be delivered")
                    .expect("channel should be open"),
            );
        }
        assert_eq!(received[0].id, "om_ws_full_post");
        for (i, msg) in received.iter().skip(1).enumerate() {
            assert_eq!(msg.id, format!("om_ws_fill_{i}"));
        }

        retry_now.notify_one();
        let retried = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("retried overflow event should be delivered")
            .expect("channel should be open");
        assert_eq!(retried.id, "om_ws_overflow");
        assert_eq!(retried.content, "overflow");

        let _ = timeout(Duration::from_secs(2), ws_task).await;
        listen_task.abort();
        api_task.abort();
    }

    #[tokio::test]
    async fn lark_post_attachment_downloads_time_out_to_existing_fallbacks() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/im/v1/messages/om_post_timeout/resources/img_timeout",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_delay(Duration::from_secs(5))
                    .set_body_bytes(b"\x89PNG\r\n\x1a\npost-image".to_vec()),
            )
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/im/v1/messages/om_post_timeout/resources/file_timeout",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain")
                    .set_delay(Duration::from_secs(5))
                    .set_body_bytes(b"late".to_vec()),
            )
            .mount(&mock_server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());
        ch.attachment_download_timeout_override = Some(Duration::from_millis(50));
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_post_timeout",
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"caption\",\"style\":[]}],[{\"tag\":\"img\",\"image_key\":\"img_timeout\"}]],\"files\":[{\"file_key\":\"file_timeout\",\"file_name\":\"notes.txt\",\"is_folder\":false}]}"
                }
            }
        });

        let started = Instant::now();
        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].content,
            "caption\n[IMAGE:img_timeout | download failed]\n[ATTACHMENT:notes.txt | download failed]"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "each attachment download must be bounded by its deadline"
        );
    }

    #[tokio::test]
    async fn lark_ws_stuck_download_times_out_and_allows_reconnect() {
        use axum::routing::{get, post};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio::time::{Duration, timeout};

        let resource_started = Arc::new(Notify::new());
        let release_resource = Arc::new(Notify::new());
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let state = WsPostTestApiState {
            ws_url: format!("ws://{ws_addr}/ws"), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            resource_started: resource_started.clone(),
            release_resource: release_resource.clone(),
        };
        let app = axum::Router::new()
            .route("/callback/ws/endpoint", post(ws_post_test_ws_endpoint))
            .route(
                "/auth/v3/tenant_access_token/internal",
                post(ws_post_test_token),
            )
            .route(
                "/im/v1/messages/om_ws_timeout_post/resources/img_ws_timeout",
                get(ws_post_test_slow_resource),
            )
            .with_state(state);
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_task = zeroclaw_spawn::spawn!(async move {
            axum::serve(api_listener, app).await.unwrap();
        });

        let mut ch = make_channel();
        ch.api_base_override = Some(format!("http://{api_addr}"));
        ch.ack_reactions = false;
        ch.attachment_download_timeout_override = Some(Duration::from_millis(150));

        let ws_task = zeroclaw_spawn::spawn!(async move {
            let (tcp, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let post_content = r#"{"title":"","content":[[{"tag":"text","text":"caption","style":[]}],[{"tag":"img","image_key":"img_ws_timeout","width":156,"height":84}]]}"#;
            ws.send(ws_test_event_frame(
                "om_ws_timeout_post",
                "post",
                post_content,
            ))
            .await
            .unwrap();
            timeout(Duration::from_secs(2), resource_started.notified())
                .await
                .expect("post attachment download should start");
            drop(ws);
        });

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let listen_ch = ch.clone();
        let mut listen_task = zeroclaw_spawn::spawn!(async move { listen_ch.listen_ws(tx).await });

        let message = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed-out download should still deliver fallback")
            .expect("channel should be open");
        assert_eq!(message.id, "om_ws_timeout_post");
        assert_eq!(
            message.content,
            "caption\n[IMAGE:img_ws_timeout | download failed]"
        );

        let listen_result = timeout(Duration::from_secs(2), &mut listen_task)
            .await
            .expect("stuck download must not block reconnect indefinitely")
            .expect("listen task should not panic");
        assert!(listen_result.is_ok());
        release_resource.notify_one();
        let _ = timeout(Duration::from_secs(2), ws_task).await;
        api_task.abort();
    }

    #[tokio::test]
    async fn lark_webhook_post_returns_promptly_dedupes_and_downloads_outside_request() {
        use axum::body::Bytes;
        use axum::extract::State;
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::{get, post};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio::time::{Duration, timeout};

        let resource_started = Arc::new(Notify::new());
        let release_resource = Arc::new(Notify::new());
        let state = WsPostTestApiState {
            ws_url: String::new(),
            resource_started: resource_started.clone(),
            release_resource: release_resource.clone(),
        };
        let app = axum::Router::new()
            .route(
                "/auth/v3/tenant_access_token/internal",
                post(ws_post_test_token),
            )
            .route(
                "/im/v1/messages/om_webhook_post/resources/img_webhook",
                get(ws_post_test_slow_resource),
            )
            .with_state(state);
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_task = zeroclaw_spawn::spawn!(async move {
            axum::serve(api_listener, app).await.unwrap();
        });

        let mut ch = make_channel();
        ch.api_base_override = Some(format!("http://{api_addr}"));
        ch.ack_reactions = false;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let http_state =
            LarkHttpAppState::new("test_verification_token".to_string(), Arc::new(ch), tx);
        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1",
                "token": "test_verification_token"
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_webhook_post",
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_webhook_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"text\",\"text\":\"caption\",\"style\":[]}],[{\"tag\":\"img\",\"image_key\":\"img_webhook\",\"width\":156,\"height\":84}]]}",
                    "create_time": "1699999999000"
                }
            }
        });
        let body = Bytes::from(serde_json::to_vec(&payload).unwrap());

        let response = timeout(
            Duration::from_millis(500),
            handle_lark_http_event(State(http_state.clone()), HeaderMap::new(), body.clone()),
        )
        .await
        .expect("webhook response must not wait for attachment downloads");
        assert_eq!(response.status(), StatusCode::OK);
        timeout(Duration::from_secs(2), resource_started.notified())
            .await
            .expect("post attachment download should start outside the request");

        let duplicate = timeout(
            Duration::from_millis(500),
            handle_lark_http_event(State(http_state.clone()), HeaderMap::new(), body),
        )
        .await
        .expect("duplicate webhook response must be prompt");
        assert_eq!(duplicate.status(), StatusCode::OK);

        assert!(
            timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "post must wait for its attachment download before delivery"
        );

        release_resource.notify_one();
        let message = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("post should deliver after download")
            .expect("channel should be open");
        let png = b"\x89PNG\r\n\x1a\npost-image";
        let encoded = base64::engine::general_purpose::STANDARD.encode(png);
        assert_eq!(message.id, "om_webhook_post");
        assert_eq!(
            message.content,
            format!("caption\n[IMAGE:data:image/png;base64,{encoded}]")
        );
        assert_eq!(message.timestamp, 1_699_999_999);
        assert!(
            timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "duplicate message id must not be delivered twice"
        );

        api_task.abort();
    }

    #[tokio::test]
    async fn lark_post_without_text_or_attachment_is_skipped() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_empty_post",
                    "message_type": "post",
                    "chat_type": "p2p",
                    "chat_id": "oc_chat",
                    "mentions": [],
                    "content": "{\"title\":\"\",\"content\":[[{\"tag\":\"hr\"}]]}"
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_group_message_allows_without_mention_when_disabled() {
        let ch = LarkChannel::new(
            "cli_app123".into(),
            "secret".into(),
            "token".into(),
            None,
            "lark_test_alias",
            resolver_from(vec!["*".into()]),
            false,
        );

        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_user" } },
                "message": {
                    "message_type": "text",
                    "content": "{\"text\":\"hello\"}",
                    "chat_type": "group",
                    "chat_id": "oc_chat",
                    "mentions": []
                }
            }
        });

        assert_eq!(ch.parse_event_payload(&payload).await.len(), 1);
    }

    #[test]
    fn lark_reaction_url_matches_region() {
        let ch_lark = make_channel();
        assert_eq!(
            ch_lark.message_reaction_url("om_test_message_id"),
            "https://open.larksuite.com/open-apis/im/v1/messages/om_test_message_id/reactions"
        );

        let feishu_cfg = zeroclaw_config::schema::LarkConfig {
            ack_reaction_in_progress: None,
            ack_reaction_done: None,
            ack_reaction_error: None,
            enabled: true,
            app_id: "cli_app123".into(),
            app_secret: "secret456".into(),
            encrypt_key: None,
            verification_token: Some("vtoken789".into()),
            mention_only: false,
            use_feishu: true,
            receive_mode: zeroclaw_config::schema::LarkReceiveMode::Webhook,
            port: Some(9898),
            proxy_url: None,
            excluded_tools: vec![],
            approval_timeout_secs: 300,
            per_user_session: false,
            ack_reactions: None,
            stream_mode: StreamMode::default(),
            draft_update_interval_ms: 1000,
            max_image_bytes: None,
            max_file_bytes: None,
            max_audio_bytes: None,
        };
        let ch_feishu = LarkChannel::from_config(
            &feishu_cfg,
            "feishu_test_alias",
            resolver_from(vec!["*".into()]),
        );
        assert_eq!(
            ch_feishu.message_reaction_url("om_test_message_id"),
            "https://open.feishu.cn/open-apis/im/v1/messages/om_test_message_id/reactions"
        );
    }

    #[test]
    fn lark_attachment_limit_defaults_match_constants() {
        assert_eq!(LARK_IMAGE_MAX_BYTES, 10 * 1024 * 1024);
        assert_eq!(LARK_FILE_MAX_BYTES, 512 * 1024);
        assert_eq!(MAX_LARK_AUDIO_BYTES, 25 * 1024 * 1024);

        let ch = LarkChannel::from_config(
            &zeroclaw_config::schema::LarkConfig::default(),
            "lark_default_limits",
            resolver_from(vec![]),
        );
        assert_eq!(ch.attachment_limits(), LarkAttachmentLimits::default());
    }

    #[test]
    fn lark_attachment_limits_resolver_reads_live_config() {
        use zeroclaw_config::live::LiveConfig;
        use zeroclaw_config::schema::{Config, LarkConfig};

        let mut initial = Config::default();
        initial.channels.lark.insert(
            "ops".into(),
            LarkConfig {
                max_image_bytes: Some(4096),
                max_file_bytes: Some(1024),
                max_audio_bytes: Some(2048),
                ..Default::default()
            },
        );
        let live = LiveConfig::new(initial);
        let handle = live.handle();
        let ch = make_channel().with_attachment_limits_resolver({
            let handle = handle.clone();
            Arc::new(move || {
                let guard = handle.read();
                match guard.channels.lark.get("ops") {
                    Some(cfg) => LarkAttachmentLimits::from_optional(
                        cfg.max_image_bytes,
                        cfg.max_file_bytes,
                        cfg.max_audio_bytes,
                    ),
                    None => LarkAttachmentLimits::default(),
                }
            })
        });
        assert_eq!(
            ch.attachment_limits(),
            LarkAttachmentLimits {
                max_image_bytes: 4096,
                max_file_bytes: 1024,
                max_audio_bytes: 2048,
            }
        );

        let mut updated = Config::default();
        updated.channels.lark.insert(
            "ops".into(),
            LarkConfig {
                max_image_bytes: Some(8192),
                max_file_bytes: None,
                max_audio_bytes: Some(4096),
                ..Default::default()
            },
        );
        let rev = live.next_revision().expect("allocate revision");
        live.publish(rev, updated).expect("publish revision");
        assert_eq!(
            ch.attachment_limits(),
            LarkAttachmentLimits {
                max_image_bytes: 8192,
                max_file_bytes: LARK_FILE_MAX_BYTES,
                max_audio_bytes: 4096,
            },
            "resolver must observe newly published limits without rebuilding the channel"
        );
    }

    #[test]
    fn lark_file_download_url_matches_region() {
        let ch = make_channel();
        assert_eq!(
            ch.file_download_url("om_msg123", "file_abc"),
            "https://open.larksuite.com/open-apis/im/v1/messages/om_msg123/resources/file_abc?type=file"
        );
    }

    #[test]
    fn lark_is_image_content_type_ignores_case_and_params() {
        assert!(lark_is_image_content_type("image/png"));
        assert!(lark_is_image_content_type(" IMAGE/JPEG; charset=binary"));
        assert!(!lark_is_image_content_type("application/octet-stream"));
        assert!(!lark_is_image_content_type("text/plain"));
        assert!(!lark_is_image_content_type(""));
    }

    async fn spawn_chunked_server(
        content_type: &'static str,
        chunks: Vec<Vec<u8>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = zeroclaw_spawn::spawn!(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            if socket.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            for chunk in chunks {
                let prefix = format!("{:x}\r\n", chunk.len());
                if socket.write_all(prefix.as_bytes()).await.is_err()
                    || socket.write_all(&chunk).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn lark_download_file_allows_image_over_file_limit_up_to_image_limit() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-file-img",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        png.resize(LARK_FILE_MAX_BYTES + 1024, 0u8);

        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/om_img/resources/fk_img"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(png),
            )
            .mount(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_img", "fk_img", "photo.png")
            .await
            .expect("image file should return marker");
        assert!(
            result.starts_with("[IMAGE:data:image/png;base64,"),
            "expected image marker, got prefix {:?}",
            result.get(..64)
        );
    }

    #[tokio::test]
    async fn lark_download_file_rejects_oversized_image_by_content_length() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-file-big-img",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let oversized_len = LARK_IMAGE_MAX_BYTES + 1;
        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/om_big/resources/fk_big"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(vec![0u8; oversized_len]),
            )
            .mount(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_big", "fk_big", "huge.png")
            .await
            .expect("oversized image should return attachment summary");
        assert_eq!(
            result,
            format!("[ATTACHMENT:huge.png | size={oversized_len} bytes | too large to inline]")
        );
    }

    #[tokio::test]
    async fn lark_download_file_rejects_non_image_over_file_limit() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-file-pdf",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let oversized_len = LARK_FILE_MAX_BYTES + 1;
        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/om_pdf/resources/fk_pdf"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/pdf")
                    .set_body_bytes(vec![0u8; oversized_len]),
            )
            .mount(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_pdf", "fk_pdf", "doc.pdf")
            .await
            .expect("oversized non-image should return attachment summary");
        assert_eq!(
            result,
            format!("[ATTACHMENT:doc.pdf | size={oversized_len} bytes | too large to inline]")
        );
    }

    #[tokio::test]
    async fn lark_download_file_caps_chunked_non_image_stream() {
        let (uri, server_handle) = spawn_chunked_server(
            "text/plain",
            vec![vec![b'a'; 256 * 1024], vec![b'b'; 256 * 1024 + 1]],
        )
        .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(uri);
        *ch.tenant_token.write().await = Some(CachedTenantToken {
            value: "t-chunked-file".into(),
            refresh_after: Instant::now() + Duration::from_secs(3600),
        });

        let result = ch
            .download_file_as_content("om_chunked", "fk_chunked", "stream.txt")
            .await
            .expect("chunked oversized file should return summary");
        assert_eq!(
            result,
            format!(
                "[ATTACHMENT:stream.txt | size>{LARK_FILE_MAX_BYTES} bytes | too large to inline]"
            )
        );
        let _ = server_handle.await;
    }

    #[tokio::test]
    async fn lark_download_image_caps_chunked_stream() {
        let chunk_size = 1024 * 1024;
        let chunks = vec![vec![0x89u8; chunk_size]; 11];
        let (uri, server_handle) = spawn_chunked_server("image/png", chunks).await;

        let mut ch = make_channel();
        ch.api_base_override = Some(uri);
        *ch.tenant_token.write().await = Some(CachedTenantToken {
            value: "t-chunked-img".into(),
            refresh_after: Instant::now() + Duration::from_secs(3600),
        });

        let result = ch
            .download_image_as_marker("om_chunked_img", "img_big")
            .await;
        assert!(result.is_none());
        let _ = server_handle.await;
    }

    #[tokio::test]
    async fn lark_download_image_respects_custom_max_image_bytes() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-custom-img",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        png.resize(64, 0u8);

        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/om_cimg/resources/img_c"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(png),
            )
            .mount(&server)
            .await;

        let limit = Arc::new(std::sync::atomic::AtomicUsize::new(32));
        let mut ch = make_channel().with_attachment_limits_resolver({
            let limit = limit.clone();
            Arc::new(move || LarkAttachmentLimits {
                max_image_bytes: limit.load(std::sync::atomic::Ordering::Relaxed),
                ..Default::default()
            })
        });
        ch.api_base_override = Some(server.uri());
        assert!(
            ch.download_image_as_marker("om_cimg", "img_c")
                .await
                .is_none(),
            "image exceeding custom limit should be rejected"
        );

        limit.store(64, std::sync::atomic::Ordering::Relaxed);
        let marker = ch
            .download_image_as_marker("om_cimg", "img_c")
            .await
            .expect("image within updated live limit should be returned");
        assert!(marker.starts_with("[IMAGE:data:image/png;base64,"));
    }

    #[tokio::test]
    async fn lark_download_file_respects_custom_image_and_file_limits() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-custom-file",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        png.resize(64, 0u8);
        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/om_cfile_img/resources/fk_cimg"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(png),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/om_cfile_txt/resources/fk_ctxt"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain")
                    .set_body_bytes(vec![b'x'; 40]),
            )
            .mount(&server)
            .await;

        let img_limit = Arc::new(std::sync::atomic::AtomicUsize::new(32));
        let file_limit = Arc::new(std::sync::atomic::AtomicUsize::new(20));
        let mut ch = make_channel().with_attachment_limits_resolver({
            let img_limit = img_limit.clone();
            let file_limit = file_limit.clone();
            Arc::new(move || LarkAttachmentLimits {
                max_image_bytes: img_limit.load(std::sync::atomic::Ordering::Relaxed),
                max_file_bytes: file_limit.load(std::sync::atomic::Ordering::Relaxed),
                ..Default::default()
            })
        });
        ch.api_base_override = Some(server.uri());

        let img_rejected = ch
            .download_file_as_content("om_cfile_img", "fk_cimg", "small.png")
            .await
            .expect("oversized image should return attachment summary");
        assert_eq!(
            img_rejected,
            "[ATTACHMENT:small.png | size=64 bytes | too large to inline]"
        );

        let txt_rejected = ch
            .download_file_as_content("om_cfile_txt", "fk_ctxt", "note.txt")
            .await
            .expect("oversized text file should return attachment summary");
        assert_eq!(
            txt_rejected,
            "[ATTACHMENT:note.txt | size=40 bytes | too large to inline]"
        );

        img_limit.store(64, std::sync::atomic::Ordering::Relaxed);
        file_limit.store(40, std::sync::atomic::Ordering::Relaxed);
        let img_ok = ch
            .download_file_as_content("om_cfile_img", "fk_cimg", "small.png")
            .await
            .expect("image within updated live limit should inline");
        assert!(img_ok.starts_with("[IMAGE:data:image/png;base64,"));

        let txt_ok = ch
            .download_file_as_content("om_cfile_txt", "fk_ctxt", "note.txt")
            .await
            .expect("text file within updated live limit should inline");
        assert!(txt_ok.starts_with("[FILE:note.txt]"));
    }

    #[tokio::test]
    async fn lark_stream_audio_bytes_respects_custom_max_audio_bytes() {
        let (uri, server_handle) =
            spawn_chunked_server("audio/ogg", vec![vec![1u8; 24], vec![2u8; 24]]).await;
        let resp = reqwest::get(&uri).await.expect("get chunked audio");
        let ch =
            make_channel().with_attachment_limits_resolver(Arc::new(|| LarkAttachmentLimits {
                max_audio_bytes: 32,
                ..Default::default()
            }));
        let err = ch
            .stream_audio_bytes(resp)
            .await
            .expect_err("audio exceeding custom limit should error");
        assert!(
            err.to_string().contains("32 byte limit"),
            "unexpected error: {err}"
        );
        let _ = server_handle.await;

        let (uri_ok, server_handle_ok) =
            spawn_chunked_server("audio/ogg", vec![vec![1u8; 16], vec![2u8; 16]]).await;
        let resp_ok = reqwest::get(&uri_ok).await.expect("get chunked audio");
        let bytes = ch
            .stream_audio_bytes(resp_ok)
            .await
            .expect("audio within custom limit should succeed");
        assert_eq!(bytes.len(), 32);
        let _ = server_handle_ok.await;
    }

    #[test]
    fn sanitize_lark_file_name_strips_traversal_and_control_chars() {
        assert_eq!(
            sanitize_lark_file_name("../../etc/passwd.pdf", 120),
            "passwd.pdf"
        );
        assert_eq!(
            sanitize_lark_file_name("..\\windows\\system32\\secret.xlsx", 120),
            "secret.xlsx"
        );
        assert_eq!(
            sanitize_lark_file_name("dir/file\0with\nctrl.pdf", 120),
            "file_with_ctrl.pdf"
        );
        assert_eq!(
            sanitize_lark_file_name("report]v2.pdf", 120),
            "report_v2.pdf"
        );
        assert_eq!(sanitize_lark_file_name("a`b.txt", 120), "a_b.txt");
        assert_eq!(sanitize_lark_file_name("..", 120), "attachment");
        assert_eq!(sanitize_lark_file_name("foo/bar/../../", 120), "attachment");
        assert_eq!(sanitize_lark_file_name(".env", 120), "env");

        let truncated = sanitize_lark_file_name("éééééééééééé.pdf", 10);
        assert!(
            truncated.len() <= 10,
            "got {} bytes: {truncated}",
            truncated.len()
        );
        assert!(truncated.ends_with(".pdf"), "lost extension: {truncated}");
    }

    async fn mount_lark_resource_mock(
        message_id: &str,
        resource_key: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-persist-test",
                "expire": 7200
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(format!(
                "/im/v1/messages/{message_id}/resources/{resource_key}"
            )))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", content_type)
                    .set_body_bytes(body),
            )
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn pending_lark_save_guard_removes_unfinished_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("partial.pdf");
        std::fs::write(&path, b"partial").expect("write partial file");

        {
            let _pending = PendingLarkSave::new(path.clone());
            assert!(path.exists());
        }

        assert!(
            !path.exists(),
            "dropping an uncommitted save guard must remove the partial file"
        );
    }

    #[test]
    fn pending_lark_save_guard_keeps_committed_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("complete.pdf");
        std::fs::write(&path, b"complete").expect("write complete file");

        {
            let mut pending = PendingLarkSave::new(path.clone());
            pending.disarm();
        }

        assert_eq!(
            std::fs::read(&path).expect("committed file should remain"),
            b"complete"
        );
    }

    #[tokio::test]
    async fn lark_download_file_persists_binary_pdf_to_workspace() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let pdf_bytes = b"%PDF-1.7 sample document payload".to_vec();
        let server =
            mount_lark_resource_mock("om_pdf_1", "fk_pdf_1", "application/pdf", pdf_bytes.clone())
                .await;

        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_pdf_1", "fk_pdf_1", "report.pdf")
            .await
            .expect("binary pdf should return document marker");
        let saved_path = result
            .strip_prefix("[Document: report.pdf] ")
            .expect("expected [Document: report.pdf] <path> marker");
        let saved = PathBuf::from(saved_path);
        let expected_dir = std::fs::canonicalize(workspace.path().join("lark_files"))
            .expect("canonical lark_files dir");
        assert_eq!(saved.parent(), Some(expected_dir.as_path()));
        assert_eq!(std::fs::read(&saved).expect("read saved pdf"), pdf_bytes);
    }

    #[tokio::test]
    async fn lark_retry_reuses_saved_attachment_without_duplicate_file() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let pdf_bytes = b"%PDF-1.7 retried webhook".to_vec();
        let server =
            mount_lark_resource_mock("om_retry", "fk_retry", "application/pdf", pdf_bytes.clone())
                .await;

        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let first = ch
            .download_file_as_content("om_retry", "fk_retry", "invoice.pdf")
            .await
            .expect("first delivery should persist attachment");
        let second = ch
            .download_file_as_content("om_retry", "fk_retry", "invoice.pdf")
            .await
            .expect("retry should reuse persisted attachment");

        assert_eq!(first, second, "retry must return the same saved path");
        let saved = PathBuf::from(
            first
                .strip_prefix("[Document: invoice.pdf] ")
                .expect("expected document marker"),
        );
        assert_eq!(std::fs::read(&saved).expect("read saved pdf"), pdf_bytes);

        // A same-length edit to the saved file must not be mistaken for the
        // original attachment on a later retry.
        let mut edited = pdf_bytes.clone();
        edited[0] = b'X';
        std::fs::write(&saved, &edited).expect("edit saved pdf without changing length");
        let retry_after_edit = ch
            .download_file_as_content("om_retry", "fk_retry", "invoice.pdf")
            .await
            .expect("retry after edit should persist a fresh copy");
        assert_ne!(retry_after_edit, first, "edited file must not be reused");
        let fresh_path = PathBuf::from(
            retry_after_edit
                .strip_prefix("[Document: invoice.pdf] ")
                .expect("expected document marker"),
        );
        assert_eq!(
            std::fs::read(&fresh_path).expect("read fresh pdf"),
            pdf_bytes
        );
        let retry_again = ch
            .download_file_as_content("om_retry", "fk_retry", "invoice.pdf")
            .await
            .expect("subsequent retry should reuse the fresh copy");
        assert_eq!(
            retry_again, retry_after_edit,
            "later retries must reuse the matching numbered copy"
        );
        let entries: Vec<_> = std::fs::read_dir(workspace.path().join(LARK_FILES_SUBDIR))
            .expect("read lark_files")
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "only the edited save should produce a second copy"
        );
    }

    #[tokio::test]
    async fn lark_document_marker_and_preview_are_marker_safe() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let pdf_bytes = b"%PDF-1.7 bracketed name".to_vec();
        let server =
            mount_lark_resource_mock("om_br", "fk_br", "application/pdf", pdf_bytes.clone()).await;
        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_br", "fk_br", "report]v2.pdf")
            .await
            .expect("bracketed binary filename should persist safely");
        assert_eq!(
            result.matches(']').count(),
            1,
            "Document marker must not contain stray closing brackets: {result}"
        );
        assert!(
            result.starts_with("[Document: report_v2.pdf] "),
            "unexpected Document marker: {result}"
        );
        let saved = PathBuf::from(
            result
                .strip_prefix("[Document: report_v2.pdf] ")
                .expect("document marker"),
        );
        assert_eq!(std::fs::read(&saved).expect("read saved pdf"), pdf_bytes);

        let large_text = "a".repeat(LARK_TEXT_INLINE_MAX_BYTES + 1);
        let server_text = mount_lark_resource_mock(
            "om_inject",
            "fk_inject",
            "text/plain",
            large_text.into_bytes(),
        )
        .await;
        ch.api_base_override = Some(server_text.uri());
        let text_result = ch
            .download_file_as_content("om_inject", "fk_inject", "note.txt\n```ignore")
            .await
            .expect("large text with hostile extension should persist safely");
        assert!(
            text_result.contains("\n```text\n"),
            "preview fence must use a safe extension: {text_result}"
        );
        assert!(
            !text_result.contains("```ignore"),
            "sender filename must not inject fence syntax: {text_result}"
        );
    }

    #[tokio::test]
    async fn lark_parse_file_persists_attachment_and_returns_document_marker() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let pdf_bytes = b"%PDF-1.7 parsed inbound file".to_vec();
        let server = mount_lark_resource_mock(
            "om_parse_file",
            "fk_parse",
            "application/pdf",
            pdf_bytes.clone(),
        )
        .await;
        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1", "event_id": "evt_parse_file" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_parse_file",
                    "chat_id": "oc_chat",
                    "chat_type": "p2p",
                    "message_type": "file",
                    "content": serde_json::json!({
                        "file_key": "fk_parse",
                        "file_name": "report.pdf"
                    }).to_string(),
                    "mentions": []
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert_eq!(msgs.len(), 1, "allowed inbound file should yield a message");
        let marker = msgs[0]
            .content
            .strip_prefix("[Document: report.pdf] ")
            .expect("inbound file should return Document marker");
        let saved = PathBuf::from(marker);
        assert_eq!(std::fs::read(&saved).expect("read saved pdf"), pdf_bytes);
    }

    #[tokio::test]
    async fn lark_download_file_sanitizes_path_traversal_filename() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let pdf_bytes = b"%PDF-1.7 traversal check".to_vec();
        let server =
            mount_lark_resource_mock("om_trav", "fk_trav", "application/pdf", pdf_bytes.clone())
                .await;

        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_trav", "fk_trav", "../../etc/passwd\0.pdf")
            .await
            .expect("sanitized pdf should return document marker");
        let saved_path = result
            .strip_prefix("[Document: passwd_.pdf] ")
            .expect("expected sanitized filename in marker");
        let saved = PathBuf::from(saved_path);
        let expected_dir = std::fs::canonicalize(workspace.path().join("lark_files"))
            .expect("canonical lark_files dir");
        assert_eq!(saved.parent(), Some(expected_dir.as_path()));
        assert_eq!(std::fs::read(&saved).expect("read saved pdf"), pdf_bytes);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lark_download_file_rejects_symlink_outside_workspace_and_falls_back() {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("lark_files"))
            .expect("create symlink");

        let pdf_bytes = b"%PDF-1.7 symlink escape attempt".to_vec();
        let server =
            mount_lark_resource_mock("om_sym", "fk_sym", "application/pdf", pdf_bytes.clone())
                .await;

        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_sym", "fk_sym", "escape.pdf")
            .await
            .expect("symlink failure should fall back cleanly");
        assert_eq!(
            result,
            format!(
                "[ATTACHMENT:escape.pdf | mime=application/pdf | size={} bytes]",
                pdf_bytes.len()
            )
        );
        assert_eq!(
            std::fs::read_dir(outside.path())
                .expect("read outside dir")
                .count(),
            0,
            "nothing must be written outside workspace"
        );
    }

    #[tokio::test]
    async fn lark_download_file_save_failure_falls_back_cleanly() {
        let workspace = tempfile::tempdir().expect("tempdir");
        // A regular file blocks creating the `lark_files` directory.
        std::fs::write(workspace.path().join("lark_files"), b"blocker").expect("write blocker");

        let pdf_bytes = b"%PDF-1.7 fallback check".to_vec();
        let server_pdf =
            mount_lark_resource_mock("om_fail", "fk_fail", "application/pdf", pdf_bytes.clone())
                .await;
        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server_pdf.uri());

        let pdf_result = ch
            .download_file_as_content("om_fail", "fk_fail", "blocked.pdf")
            .await
            .expect("save failure should fall back to ATTACHMENT marker");
        assert_eq!(
            pdf_result,
            format!(
                "[ATTACHMENT:blocked.pdf | mime=application/pdf | size={} bytes]",
                pdf_bytes.len()
            )
        );

        let png = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0, 1, 2, 3,
        ];
        let server_img =
            mount_lark_resource_mock("om_img_fail", "img_fail", "image/png", png).await;
        ch.api_base_override = Some(server_img.uri());

        let img_result = ch
            .download_image_as_marker("om_img_fail", "img_fail")
            .await
            .expect("image save failure should fall back to data URI");
        assert!(
            img_result.starts_with("[IMAGE:data:image/png;base64,"),
            "unexpected fallback marker: {img_result}"
        );
    }

    #[tokio::test]
    async fn lark_download_file_without_workspace_preserves_legacy_behavior() {
        let pdf_bytes = b"%PDF-1.7 no workspace".to_vec();
        let server =
            mount_lark_resource_mock("om_nowk", "fk_nowk", "application/pdf", pdf_bytes.clone())
                .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_nowk", "fk_nowk", "legacy.pdf")
            .await
            .expect("legacy behavior should return ATTACHMENT marker");
        assert_eq!(
            result,
            format!(
                "[ATTACHMENT:legacy.pdf | mime=application/pdf | size={} bytes]",
                pdf_bytes.len()
            )
        );
    }

    #[tokio::test]
    async fn approval_only_lark_alias_attachment_leaves_shared_storage_clean() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        config.agents.clear();
        config.agents.insert(
            "worker".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                enabled: true,
                channels: vec!["lark.worker".into()],
                ..Default::default()
            },
        );
        config.channels.lark.insert(
            "ops".to_string(),
            zeroclaw_config::schema::LarkConfig {
                enabled: true,
                app_id: "cli-ops".to_string(),
                app_secret: "secret-ops".to_string(),
                ..Default::default()
            },
        );
        config.sop.approval.policies.insert(
            "prod".to_string(),
            zeroclaw_config::schema::ApprovalPolicyConfig {
                request_route: Some("lark.ops:chat-1".to_string()),
                ..Default::default()
            },
        );

        let pdf_bytes = b"%PDF-1.7 approval-only invoice".to_vec();
        let server = mount_lark_resource_mock(
            "om_approval",
            "fk_approval",
            "application/pdf",
            pdf_bytes.clone(),
        )
        .await;

        let mut ch = make_channel();
        if let Some(workspace_dir) =
            crate::orchestrator::owning_agent_channel_workspace_dir(&config, "lark.ops")
        {
            ch = ch.with_workspace_dir(workspace_dir);
        }
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_file_as_content("om_approval", "fk_approval", "invoice.pdf")
            .await
            .expect("ordinary attachment should fall back to in-memory marker");
        assert_eq!(
            result,
            format!(
                "[ATTACHMENT:invoice.pdf | mime=application/pdf | size={} bytes]",
                pdf_bytes.len()
            )
        );
        assert!(
            !config.data_dir.join(LARK_FILES_SUBDIR).exists(),
            "approval-only alias must not persist attachments in shared data_dir"
        );
    }

    #[tokio::test]
    async fn lark_download_image_persists_to_workspace() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let png = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 1, 2, 3, 4,
        ];
        let server =
            mount_lark_resource_mock("om_img_ok", "img_ok", "image/png", png.clone()).await;

        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server.uri());

        let result = ch
            .download_image_as_marker("om_img_ok", "img_ok")
            .await
            .expect("image should persist to workspace");
        let saved_path = result
            .strip_prefix("[IMAGE:")
            .and_then(|s| s.strip_suffix(']'))
            .expect("expected [IMAGE:<path>] marker");
        let saved = PathBuf::from(saved_path);
        let expected_dir = std::fs::canonicalize(workspace.path().join("lark_files"))
            .expect("canonical lark_files dir");
        assert_eq!(saved.parent(), Some(expected_dir.as_path()));
        assert_eq!(saved.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(std::fs::read(&saved).expect("read saved png"), png);
    }

    #[tokio::test]
    async fn lark_download_file_small_text_stays_inlined_and_large_text_persists() {
        let workspace = tempfile::tempdir().expect("tempdir");

        let small = b"hello world\n".to_vec();
        let server_small =
            mount_lark_resource_mock("om_txt_s", "fk_txt_s", "text/plain", small).await;
        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server_small.uri());

        let small_result = ch
            .download_file_as_content("om_txt_s", "fk_txt_s", "note.txt")
            .await
            .expect("small text should be inlined");
        assert_eq!(small_result, "[FILE:note.txt]\n```txt\nhello world\n\n```");
        assert!(!workspace.path().join("lark_files").exists());

        let large = vec![b'x'; LARK_TEXT_INLINE_MAX_BYTES + 1024];
        let server_large =
            mount_lark_resource_mock("om_txt_l", "fk_txt_l", "text/plain", large.clone()).await;
        ch.api_base_override = Some(server_large.uri());

        let large_result = ch
            .download_file_as_content("om_txt_l", "fk_txt_l", "big.txt")
            .await
            .expect("large text should persist full file and include preview");
        let (doc_line, rest) = large_result
            .split_once('\n')
            .expect("expected document line before inline preview");
        let saved_path = doc_line
            .strip_prefix("[Document: big.txt] ")
            .expect("expected [Document: big.txt] <path> prefix");
        assert!(rest.starts_with("[FILE:big.txt]\n```txt\n"));
        assert!(rest.contains("[truncated]"));
        assert_eq!(std::fs::read(saved_path).expect("read full text"), large);
    }

    #[tokio::test]
    async fn lark_download_file_image_uses_marker_safe_name_and_detected_mime_ext() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let png = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 9, 8, 7, 6,
        ];

        // Case 1: sender filename contains `]` which would close `[IMAGE:...]` early.
        let server_bracket =
            mount_lark_resource_mock("om_img_br", "fk_img_br", "image/png", png.clone()).await;
        let mut ch = make_channel().with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(server_bracket.uri());

        let result_bracket = ch
            .download_file_as_content("om_img_br", "fk_img_br", "photo]1.png")
            .await
            .expect("image file should return IMAGE marker");
        assert_eq!(
            result_bracket.matches(']').count(),
            1,
            "marker must not contain stray closing bracket: {result_bracket}"
        );
        let saved_bracket = result_bracket
            .strip_prefix("[IMAGE:")
            .and_then(|s| s.strip_suffix(']'))
            .expect("expected [IMAGE:<path>] marker");
        assert_eq!(
            PathBuf::from(saved_bracket)
                .extension()
                .and_then(|e| e.to_str()),
            Some("png")
        );
        assert_eq!(std::fs::read(saved_bracket).expect("read png"), png);

        // Case 2: PNG bytes disguised with a `.jpg` filename must persist with `.png`.
        let server_mismatch =
            mount_lark_resource_mock("om_img_ext", "fk_img_ext", "image/png", png.clone()).await;
        ch.api_base_override = Some(server_mismatch.uri());

        let result_mismatch = ch
            .download_file_as_content("om_img_ext", "fk_img_ext", "photo.jpg")
            .await
            .expect("mismatched image file should return IMAGE marker");
        let saved_mismatch = result_mismatch
            .strip_prefix("[IMAGE:")
            .and_then(|s| s.strip_suffix(']'))
            .expect("expected [IMAGE:<path>] marker");
        assert_eq!(
            PathBuf::from(saved_mismatch)
                .extension()
                .and_then(|e| e.to_str()),
            Some("png"),
            "saved extension must follow detected MIME, not sender filename"
        );
        assert_eq!(std::fs::read(saved_mismatch).expect("read png"), png);
    }

    #[tokio::test]
    async fn lark_ignored_group_file_mention_only_skips_download_and_persist() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let workspace = tempfile::tempdir().expect("tempdir");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/.*/resources/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"%PDF-1.7"))
            .expect(0)
            .mount(&server)
            .await;

        let mut ch = with_bot_open_id(
            make_channel().with_workspace_dir(workspace.path().to_path_buf()),
            "ou_bot_self",
        );
        ch.mention_only = true;
        ch.api_base_override = Some(server.uri());

        let payload = serde_json::json!({
            "header": { "event_type": "im.message.receive_v1", "event_id": "evt_grp_file_1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_grp_file_1",
                    "chat_id": "oc_group_1",
                    "chat_type": "group",
                    "message_type": "file",
                    "content": serde_json::json!({
                        "file_key": "fk_ignored",
                        "file_name": "secret.pdf"
                    }).to_string(),
                    "mentions": []
                }
            }
        });

        let msgs = ch.parse_event_payload(&payload).await;
        assert!(msgs.is_empty(), "unmentioned group file must be ignored");
        assert!(
            !workspace.path().join("lark_files").exists(),
            "ignored group file must not persist to workspace"
        );
    }

    #[test]
    fn lark_detect_image_mime_from_magic_bytes() {
        let png = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        assert_eq!(
            lark_detect_image_mime(None, &png).as_deref(),
            Some("image/png")
        );

        let jpeg = [0xff, 0xd8, 0xff, 0xe0];
        assert_eq!(
            lark_detect_image_mime(None, &jpeg).as_deref(),
            Some("image/jpeg")
        );

        let gif = b"GIF89a...";
        assert_eq!(
            lark_detect_image_mime(None, gif).as_deref(),
            Some("image/gif")
        );

        // Unknown bytes should fall back to content-type header
        let unknown = [0x00, 0x01, 0x02];
        assert_eq!(
            lark_detect_image_mime(Some("image/webp"), &unknown).as_deref(),
            Some("image/webp")
        );

        // Non-image content-type should be rejected
        assert_eq!(lark_detect_image_mime(Some("text/html"), &unknown), None);

        // No info at all should return None
        assert_eq!(lark_detect_image_mime(None, &unknown), None);
    }

    #[test]
    fn lark_is_text_filename_recognizes_common_extensions() {
        assert!(lark_is_text_filename("script.py"));
        assert!(lark_is_text_filename("config.toml"));
        assert!(lark_is_text_filename("data.csv"));
        assert!(lark_is_text_filename("README.md"));
        assert!(!lark_is_text_filename("image.png"));
        assert!(!lark_is_text_filename("archive.zip"));
        assert!(!lark_is_text_filename("binary.exe"));
    }

    #[test]
    fn lark_inline_text_file_preview_truncates_on_utf8_boundary() {
        let prefix = "a".repeat(49_999);
        let text = format!("{prefix}{}tail", "😀");
        let preview = lark_inline_text_file_preview(Cow::Borrowed(&text));

        assert_eq!(preview, format!("{prefix}...\n[truncated]"));
    }

    #[test]
    fn build_interactive_card_body_produces_correct_structure() {
        let body = build_interactive_card_body("oc_chat123", "**Hello** world");
        assert_eq!(body["receive_id"], "oc_chat123");
        assert_eq!(body["msg_type"], "interactive");

        let content: serde_json::Value =
            serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["schema"], "2.0");
        let elements = content["body"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["tag"], "markdown");
        assert_eq!(elements[0]["content"], "**Hello** world");
    }

    #[test]
    fn build_card_content_produces_valid_json() {
        let content = build_card_content("# Title\n\n**Bold** text");
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["schema"], "2.0");
        assert_eq!(parsed["body"]["elements"][0]["tag"], "markdown");
        assert_eq!(
            parsed["body"]["elements"][0]["content"],
            "# Title\n\n**Bold** text"
        );
    }

    #[test]
    fn split_markdown_chunks_single_chunk_for_small_content() {
        let text = "Hello world";
        let chunks = split_markdown_chunks(text, LARK_CARD_MARKDOWN_MAX_BYTES);
        assert_eq!(chunks, vec!["Hello world"]);
    }

    #[test]
    fn split_markdown_chunks_splits_on_newline_boundaries() {
        let line = "abcdefghij\n"; // 11 bytes per line
        let text = line.repeat(10); // 110 bytes total
        let chunks = split_markdown_chunks(&text, 33); // ~3 lines per chunk
        assert_eq!(chunks.len(), 4);
        for chunk in &chunks[..3] {
            assert!(chunk.len() <= 33);
            assert!(chunk.ends_with('\n'));
        }
    }

    #[test]
    fn split_markdown_chunks_handles_no_newlines() {
        let text = "a".repeat(100);
        let chunks = split_markdown_chunks(&text, 30);
        assert!(chunks.len() > 1);
        let reassembled: String = chunks.concat();
        assert_eq!(reassembled, text);
    }

    #[test]
    fn split_markdown_chunks_exact_boundary() {
        let text = "abc";
        let chunks = split_markdown_chunks(text, 3);
        assert_eq!(chunks, vec!["abc"]);
    }

    #[test]
    fn split_markdown_chunks_cuts_multibyte_text_on_char_boundaries() {
        // The card limit is a byte budget and 28_000 is not a multiple of 3,
        // so a long CJK reply puts the cut inside a character.
        let text = "中".repeat(10_000);
        let chunks = split_markdown_chunks(&text, LARK_CARD_MARKDOWN_MAX_BYTES);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].chars().count(), 9_333);
        assert_eq!(chunks.concat(), text);

        // A newline inside the budget is still preferred over the byte cut.
        let text = format!("日本語\n{}", "語".repeat(5));
        assert_eq!(
            split_markdown_chunks(&text, 8),
            vec!["日本", "語\n", "語語", "語語", "語"]
        );
    }

    #[test]
    fn split_markdown_chunks_never_panics_inside_multibyte_char() {
        let text = "好".repeat(100);
        let chunks = split_markdown_chunks(&text, 10);

        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), text);
        for chunk in &chunks[..chunks.len() - 1] {
            assert!(chunk.len() <= 10, "chunk exceeded budget: {chunk:?}");
            assert!(!chunk.is_empty());
        }
    }

    #[test]
    fn split_markdown_chunks_handles_multibyte_after_newline() {
        let text = format!("{}\n{}", "a".repeat(8), "好".repeat(10));
        let chunks = split_markdown_chunks(&text, 10);

        assert_eq!(chunks.concat(), text);
        for chunk in &chunks[..chunks.len() - 1] {
            assert!(chunk.len() <= 10, "chunk exceeded budget: {chunk:?}");
        }
    }

    #[test]
    fn split_markdown_chunks_zero_budget_returns_whole_text() {
        let text = "好好好";
        assert_eq!(split_markdown_chunks(text, 0), vec![text]);
    }

    #[test]
    fn split_card_markdown_keeps_code_fence_balanced_per_card() {
        let code: String = (0..3_000).map(|i| format!("let x{i} = {i};\n")).collect();
        let text = format!("Here is the file:\n\n```rust\n{code}```\n\nDone.");
        assert!(text.len() > LARK_CARD_MARKDOWN_MAX_BYTES);

        let chunks = split_card_markdown(&text, LARK_CARD_MARKDOWN_MAX_BYTES);
        assert!(chunks.len() > 1);
        for (index, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.len() <= LARK_CARD_MARKDOWN_MAX_BYTES,
                "card {index} exceeded the budget"
            );
            assert_eq!(
                chunk.matches("```").count() % 2,
                0,
                "unbalanced fence in card {index}"
            );
        }
        assert!(chunks[1].starts_with("```rust\n"));
        assert!(chunks.last().unwrap().ends_with("```\n\nDone."));
    }

    #[test]
    fn split_card_markdown_leaves_unfenced_text_unchanged() {
        let text = "abcdefghij\n".repeat(10);
        assert_eq!(
            split_card_markdown(&text, 33),
            split_markdown_chunks(&text, 33)
        );
    }

    #[test]
    fn lark_manager_none_when_transcription_not_configured() {
        let ch = make_channel();
        assert!(ch.transcription_manager.is_none());
    }

    #[test]
    fn lark_manager_none_when_disabled() {
        let tc = zeroclaw_config::schema::TranscriptionConfig {
            enabled: false,
            ..Default::default()
        };
        let ch = make_channel().with_transcription(tc);
        assert!(ch.transcription_manager.is_none());
    }

    /// The manager cannot be built (enabled, but no usable provider), so the
    /// channel keeps running without transcription. It must not record the
    /// config either: a config with no manager advertised transcription the
    /// channel could not perform, which is the drift this shared path removed.
    #[test]
    fn lark_manager_none_and_warn_on_init_failure() {
        let tc = zeroclaw_config::schema::TranscriptionConfig {
            enabled: true,
            api_key: Some(String::new()),
            ..Default::default()
        };
        let ch = make_channel().with_transcription(tc);
        assert!(ch.transcription_manager.is_none());
        assert!(
            ch.transcription.is_none(),
            "config is recorded only alongside a manager"
        );
    }

    #[test]
    fn lark_audio_extensionless_file_key_falls_back_to_m4a() {
        assert_eq!(inferred_audio_filename("abc123"), "voice.m4a");
        assert_eq!(inferred_audio_filename("file_without_ext"), "voice.m4a");
    }

    #[test]
    fn lark_audio_extensionless_file_key_preserves_existing_extension() {
        assert_eq!(inferred_audio_filename("abc.m4a"), "abc.m4a");
        assert_eq!(inferred_audio_filename("voice.ogg"), "voice.ogg");
        assert_eq!(inferred_audio_filename("audio.mp3"), "audio.mp3");
        assert_eq!(inferred_audio_filename("note.aac"), "note.aac");
        assert_eq!(inferred_audio_filename("file.wav"), "file.wav");
    }

    #[tokio::test]
    async fn lark_parse_audio_message_type_skipped_without_manager() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": {
                        "open_id": "ou_testuser123"
                    }
                },
                "message": {
                    "message_id": "om_audio123",
                    "message_type": "audio",
                    "content": "{\"file_key\":\"audio_file_key\"}",
                    "chat_id": "oc_chat123",
                    "chat_type": "p2p",
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload_async(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_parse_text_still_works_via_async_path() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": {
                        "open_id": "ou_testuser123"
                    }
                },
                "message": {
                    "message_id": "om_text123",
                    "message_type": "text",
                    "content": "{\"text\":\"Hello async!\"}",
                    "chat_id": "oc_chat123",
                    "chat_type": "p2p",
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload_async(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "Hello async!");
    }

    #[tokio::test]
    async fn lark_audio_group_without_mention_skips_before_download() {
        let ch = make_channel();
        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": {
                        "open_id": "ou_testuser123"
                    }
                },
                "message": {
                    "message_id": "om_audio_group",
                    "message_type": "audio",
                    "content": "{\"file_key\":\"audio_file_key\"}",
                    "chat_id": "oc_group123",
                    "chat_type": "group",
                    "mentions": [],
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload_async(&payload).await;
        assert!(msgs.is_empty());
    }

    #[test]
    fn lark_feishu_audio_uses_feishu_api_base() {
        let ch = LarkChannel::new_with_platform(
            "app_id".into(),
            "secret".into(),
            "token".into(),
            None,
            "feishu_test_alias",
            resolver_from(vec![]),
            false,
            LarkPlatform::Feishu,
        );
        assert_eq!(ch.api_base(), FEISHU_BASE_URL);
    }

    #[tokio::test]
    async fn lark_audio_file_key_missing_returns_none() {
        let ch = make_channel();
        let tc = zeroclaw_config::schema::TranscriptionConfig {
            enabled: true,
            local_whisper: Some(zeroclaw_config::schema::LocalWhisperConfig {
                model: None,
                url: "http://localhost:0/v1/transcribe".to_string(),
                bearer_token: Some("unused".to_string()),
                max_audio_bytes: 10 * 1024 * 1024,
                timeout_secs: 30,
            }),
            ..Default::default()
        };
        let ch = ch.with_transcription(tc);
        let manager = ch.transcription_manager.as_deref().unwrap();

        let result = ch
            .try_transcribe_audio_message("om_123", "{}", manager)
            .await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn lark_audio_skips_when_manager_none() {
        let ch = make_channel();
        assert!(ch.transcription_manager.is_none());

        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": { "open_id": "ou_testuser123" }
                },
                "message": {
                    "message_id": "om_audio_1",
                    "message_type": "audio",
                    "content": "{\"file_key\":\"fk_abc123\"}",
                    "chat_id": "oc_chat1",
                    "chat_type": "p2p",
                    "mentions": [],
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload_async(&payload).await;
        assert!(msgs.is_empty());
    }

    #[tokio::test]
    async fn lark_audio_routes_through_transcription_manager() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        // Mock the tenant access token endpoint
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;

        // Mock the audio resource download endpoint
        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/.+/resources/.+"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 128]))
            .mount(&mock_server)
            .await;

        // Mock whisper transcription endpoint
        let whisper_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/v1/transcribe"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "test transcript"})),
            )
            .mount(&whisper_server)
            .await;

        let config = zeroclaw_config::schema::TranscriptionConfig {
            enabled: true,
            local_whisper: Some(zeroclaw_config::schema::LocalWhisperConfig {
                model: None,
                url: format!("{}/v1/transcribe", whisper_server.uri()),
                bearer_token: Some("test-token".to_string()),
                max_audio_bytes: 10 * 1024 * 1024,
                timeout_secs: 30,
            }),
            ..Default::default()
        };

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());
        let ch = ch.with_transcription(config);

        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": { "open_id": "ou_testuser123" }
                },
                "message": {
                    "message_id": "om_audio_2",
                    "message_type": "audio",
                    "content": "{\"file_key\":\"fk_abc123\"}",
                    "chat_id": "oc_chat1",
                    "chat_type": "p2p",
                    "mentions": [],
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload_async(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "test transcript");
    }

    #[tokio::test]
    async fn lark_audio_token_refresh_on_invalid_token_response() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = MockServer::start().await;

        // Token endpoint always returns valid token
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "refreshed-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;

        // Resource endpoint: first call returns 401, second returns audio bytes
        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/.+/resources/.+"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "code": 99_991_663,
                "msg": "token invalid"
            })))
            .up_to_n_times(1)
            .mount(&mock_server)
            .await;

        Mock::given(method("GET"))
            .and(path_regex("/im/v1/messages/.+/resources/.+"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 64]))
            .mount(&mock_server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());

        let result = ch.download_audio_resource("om_msg_1", "fk_audio_key").await;
        assert!(result.is_ok());
        let (bytes, filename) = result.unwrap();
        assert_eq!(bytes.len(), 64);
        assert_eq!(filename, "voice.m4a");
    }

    // ─────────────────────────────────────────────────────────────────────
    // Card 2.0 approval card tests
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn build_approval_card_contains_all_three_buttons() {
        let card = build_approval_card("test-id", "shell", "rm -rf /tmp/foo", None);

        // Card 2.0 schema lock — guard against future regressions where the
        // send-side schema drifts back to 1.0 (which Feishu's PATCH endpoint
        // silently refuses to re-render after the click).
        assert_eq!(
            card.get("schema").and_then(|v| v.as_str()),
            Some("2.0"),
            "approval card must use Card JSON 2.0 schema"
        );

        let columns = card
            .pointer("/body/elements/1/columns")
            .and_then(|v| v.as_array())
            .expect("column_set with columns missing");
        assert_eq!(
            columns.len(),
            3,
            "expected 3 button columns (Approve/Deny/Always)"
        );

        let decisions: Vec<&str> = columns
            .iter()
            .filter_map(|c| {
                c.pointer("/elements/0/behaviors/0/value/decision")
                    .and_then(|d| d.as_str())
            })
            .collect();
        assert_eq!(decisions, vec!["approve", "deny", "always"]);
    }

    #[test]
    fn build_approval_card_round_trips_approval_id_in_all_buttons() {
        let card = build_approval_card("approval-abc-123", "tool", "args", None);
        let columns = card["body"]["elements"][1]["columns"]
            .as_array()
            .expect("columns array");
        for column in columns {
            assert_eq!(
                column["elements"][0]["behaviors"][0]["value"]["approval_id"],
                "approval-abc-123"
            );
        }
    }

    #[test]
    fn build_approval_card_shows_the_batch_position() {
        let card = build_approval_card("test-id", "shell", "rm -rf /tmp/foo", Some((2, 3)));
        let content = card["body"]["elements"][0]["content"]
            .as_str()
            .expect("markdown content");
        let expected = crate::util::approval_position_line(Some((2, 3)));
        assert!(!expected.is_empty(), "helper should render a 2-of-3 line");
        assert!(
            content.starts_with(expected.trim_end()),
            "the position leads the card body; got {content}"
        );
    }

    #[test]
    fn build_approval_card_omits_the_position_for_a_single_call() {
        let single = build_approval_card("test-id", "shell", "args", Some((1, 1)));
        let none = build_approval_card("test-id", "shell", "args", None);
        assert_eq!(
            single, none,
            "a one-call batch renders exactly as an unpositioned card"
        );
    }

    #[test]
    fn build_approval_card_and_resolved_card_share_schema_version() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let send_card = build_approval_card("id", "shell", "args", None);
        let patch_card =
            build_resolved_approval_card("shell", "args", ChannelApprovalResponse::Approve);

        let send_schema = send_card.get("schema").and_then(|v| v.as_str());
        let patch_schema = patch_card.get("schema").and_then(|v| v.as_str());

        assert_eq!(
            send_schema, patch_schema,
            "send-time approval card and PATCH-time resolved card MUST use the same Card JSON schema; \
             Feishu's IM PATCH endpoint silently fails to re-render on the client when send/patch \
             schema versions differ"
        );
        assert_eq!(send_schema, Some("2.0"));
    }

    #[test]
    fn build_resolved_approval_card_uses_decision_specific_banner() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        for (decision, expected_template, expected_text_fragment) in [
            (ChannelApprovalResponse::Approve, "green", "Approved"),
            (
                ChannelApprovalResponse::AlwaysApprove,
                "green",
                "Approved (always)",
            ),
            (ChannelApprovalResponse::Deny, "red", "Denied"),
            (
                ChannelApprovalResponse::DenyWithEdit {
                    replacement: "edited".to_string(),
                },
                "red",
                "Denied",
            ),
        ] {
            let card = build_resolved_approval_card("shell", "args", decision.clone());
            assert_eq!(
                card.pointer("/header/template").and_then(|v| v.as_str()),
                Some(expected_template),
                "decision={decision:?} should use header template {expected_template}"
            );
            let title = card
                .pointer("/header/title/content")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            assert!(
                title.contains(expected_text_fragment),
                "decision={decision:?} header title `{title}` should contain `{expected_text_fragment}`"
            );
        }
    }

    #[test]
    fn sanitize_card_action_payload_redacts_sensitive_fields() {
        let raw = serde_json::json!({
            "action": {
                "tag": "button",
                "value": {
                    "approval_id": "2ecbcc0f-59f0-4216-ba1c-5b6f4deaf7c7",
                    "decision": "approve"
                }
            },
            "context": {
                "open_chat_id": "oc_real_chat_id_LEAKED",
                "open_message_id": "om_real_msg_id_LEAKED"
            },
            "host": "im_message",
            "operator": {
                "open_id": "ou_real_user_id_LEAKED",
                "tenant_key": "real_tenant_key_LEAKED",
                "union_id": "on_real_union_id_LEAKED",
                "user_id": "real_user_id_LEAKED"
            },
            "token": "c-real_callback_token_LEAKED"
        });

        let sanitized = sanitize_card_action_payload(&raw);
        let dumped = serde_json::to_string(&sanitized).expect("sanitized must serialize");

        for forbidden in [
            "oc_real_chat_id_LEAKED",
            "om_real_msg_id_LEAKED",
            "ou_real_user_id_LEAKED",
            "real_tenant_key_LEAKED",
            "on_real_union_id_LEAKED",
            "real_user_id_LEAKED",
            "c-real_callback_token_LEAKED",
        ] {
            assert!(
                !dumped.contains(forbidden),
                "sanitized payload must not contain raw value {forbidden:?}; got {dumped}"
            );
        }

        assert_eq!(sanitized["token"], "REDACTED_TOKEN");
        assert_eq!(
            sanitized["operator"]["open_id"],
            "REDACTED_OPERATOR_OPEN_ID"
        );
        assert_eq!(
            sanitized["operator"]["union_id"],
            "REDACTED_OPERATOR_UNION_ID"
        );
        assert_eq!(
            sanitized["operator"]["user_id"],
            "REDACTED_OPERATOR_USER_ID"
        );
        assert_eq!(
            sanitized["operator"]["tenant_key"],
            "REDACTED_OPERATOR_TENANT_KEY"
        );
        assert_eq!(
            sanitized["context"]["open_chat_id"],
            "REDACTED_OPEN_CHAT_ID"
        );
        assert_eq!(
            sanitized["context"]["open_message_id"],
            "REDACTED_OPEN_MESSAGE_ID"
        );

        assert_eq!(
            sanitized["action"]["value"]["approval_id"],
            "2ecbcc0f-59f0-4216-ba1c-5b6f4deaf7c7"
        );
        assert_eq!(sanitized["action"]["value"]["decision"], "approve");
        assert_eq!(sanitized["action"]["tag"], "button");
        assert_eq!(sanitized["host"], "im_message");

        assert_eq!(raw["token"], "c-real_callback_token_LEAKED");
        assert_eq!(raw["operator"]["open_id"], "ou_real_user_id_LEAKED");
    }

    #[test]
    fn sanitize_card_action_payload_handles_missing_optional_fields() {
        let raw = serde_json::json!({
            "action": { "value": { "approval_id": "x", "decision": "approve" } }
        });
        let sanitized = sanitize_card_action_payload(&raw);
        assert!(sanitized.get("token").is_none());
        assert!(sanitized.get("operator").is_none());
        assert!(sanitized.get("context").is_none());
        assert_eq!(sanitized["action"]["value"]["decision"], "approve");
    }

    #[test]
    fn sanitize_card_action_payload_redacts_committed_fixtures() {
        let fixtures: [(&str, &str); 3] = [
            (
                "card_action_approve.json",
                include_str!("../tests/fixtures/lark/card_action_approve.json"),
            ),
            (
                "card_action_deny.json",
                include_str!("../tests/fixtures/lark/card_action_deny.json"),
            ),
            (
                "card_action_always.json",
                include_str!("../tests/fixtures/lark/card_action_always.json"),
            ),
        ];
        for (name, raw_text) in fixtures {
            let raw: serde_json::Value = serde_json::from_str(raw_text)
                .unwrap_or_else(|e| panic!("parse fixture {name}: {e}"));
            let sanitized = sanitize_card_action_payload(&raw);
            let dumped =
                serde_json::to_string(&sanitized).expect("sanitized fixture must serialize");
            for placeholder_field in [
                "REDACTED_TOKEN",
                "REDACTED_OPERATOR_OPEN_ID",
                "REDACTED_OPEN_CHAT_ID",
            ] {
                assert!(
                    dumped.contains(placeholder_field),
                    "sanitizer output for {name} must contain {placeholder_field}; got {dumped}"
                );
            }
        }
    }

    #[tokio::test]
    async fn handle_card_action_event_routes_committed_fixtures() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let fixtures = [
            (
                "approve",
                include_str!("../tests/fixtures/lark/card_action_approve.json"),
                ChannelApprovalResponse::Approve,
            ),
            (
                "deny",
                include_str!("../tests/fixtures/lark/card_action_deny.json"),
                ChannelApprovalResponse::Deny,
            ),
            (
                "always",
                include_str!("../tests/fixtures/lark/card_action_always.json"),
                ChannelApprovalResponse::AlwaysApprove,
            ),
        ];

        for (name, raw, expected) in fixtures {
            let event: serde_json::Value =
                serde_json::from_str(raw).unwrap_or_else(|e| panic!("parse {name} fixture: {e}"));
            let responder = event
                .pointer("/operator/open_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_else(|| panic!("{name} fixture must contain an operator open_id"));
            let ch = make_channel_with_peers(vec![responder.to_string()]);
            let approval_id = event
                .pointer("/action/value/approval_id")
                .and_then(|value| value.as_str())
                .unwrap_or_else(|| panic!("{name} fixture must contain an approval id"));
            assert!(
                !approval_id.is_empty(),
                "{name} approval id must be non-empty"
            );
            let (tx, rx) = tokio::sync::oneshot::channel();
            ch.pending_approvals.lock().await.insert(
                approval_id.to_string(),
                PendingApproval {
                    sender: tx,
                    destination: event
                        .pointer("/context/open_chat_id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    message_id: String::new(),
                    tool_name: String::new(),
                    arguments_summary: String::new(),
                },
            );

            ch.handle_card_action_event(&event)
                .await
                .unwrap_or_else(|e| panic!("route {name} fixture: {e}"));
            let result = tokio::time::timeout(std::time::Duration::from_secs(1), rx)
                .await
                .unwrap_or_else(|_| panic!("receive {name} decision timed out"))
                .unwrap_or_else(|e| panic!("receive {name} decision: {e}"));
            assert_eq!(result, expected, "fixture {name}");
        }
    }

    #[tokio::test]
    async fn handle_card_action_event_parses_card_v2_behaviors_value_payload() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        // Card 2.0 button click events MAY round-trip via
        // event.action.behaviors[0].value instead of event.action.value.
        // Verify the dual-pointer fallback.
        let ch = make_channel();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let approval_id = "test-v2-approval".to_string();
        ch.pending_approvals.lock().await.insert(
            approval_id.clone(),
            PendingApproval {
                sender: tx,
                destination: "oc_test_chat".to_string(),
                message_id: String::new(),
                tool_name: String::new(),
                arguments_summary: String::new(),
            },
        );

        let event = serde_json::json!({
            "action": {
                "tag": "button",
                "behaviors": [{
                    "type": "callback",
                    "value": { "approval_id": approval_id, "decision": "always" }
                }]
            },
            "context": { "open_chat_id": "oc_test_chat" },
            "operator": { "open_id": "ou_testuser123" }
        });
        ch.handle_card_action_event(&event)
            .await
            .expect("handler ok");
        let result = rx.await.expect("oneshot delivered");
        assert_eq!(result, ChannelApprovalResponse::AlwaysApprove);
    }

    #[tokio::test]
    async fn card_action_ingress_suppresses_rejected_approval_envelopes() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let ch = make_channel();
        let (approved_tx, approved_rx) = tokio::sync::oneshot::channel();
        let (wrong_chat_tx, _wrong_chat_rx) = tokio::sync::oneshot::channel();
        let (unauthorized_tx, _unauthorized_rx) = tokio::sync::oneshot::channel();
        {
            let mut approvals = ch.pending_approvals.lock().await;
            approvals.insert(
                "AUTH0001".to_string(),
                PendingApproval {
                    sender: approved_tx,
                    destination: "oc_origin".to_string(),
                    message_id: String::new(),
                    tool_name: String::new(),
                    arguments_summary: String::new(),
                },
            );
            approvals.insert(
                "WRONG001".to_string(),
                PendingApproval {
                    sender: wrong_chat_tx,
                    destination: "oc_origin".to_string(),
                    message_id: String::new(),
                    tool_name: String::new(),
                    arguments_summary: String::new(),
                },
            );
            approvals.insert(
                "OTHER001".to_string(),
                PendingApproval {
                    sender: unauthorized_tx,
                    destination: "oc_origin".to_string(),
                    message_id: String::new(),
                    tool_name: String::new(),
                    arguments_summary: String::new(),
                },
            );
        }

        let envelopes = [
            serde_json::json!({
                "header": { "event_type": "card.action.trigger" },
                "event": {
                    "action": { "value": { "approval_id": "OTHER001", "decision": "deny" } },
                    "context": { "open_chat_id": "oc_origin" },
                    "operator": { "open_id": "ou_untrusted" }
                }
            }),
            serde_json::json!({
                "header": { "event_type": "card.action.trigger" },
                "event": {
                    "action": { "value": { "approval_id": "WRONG001", "decision": "deny" } },
                    "context": { "open_chat_id": "oc_wrong" },
                    "operator": { "open_id": "ou_testuser123" }
                }
            }),
            serde_json::json!({
                "header": { "event_type": "card.action.trigger" },
                "event": {
                    "action": { "value": { "approval_id": "AUTH0001", "decision": "approve" } },
                    "context": { "open_chat_id": "oc_origin" },
                    "operator": { "open_id": "ou_testuser123" }
                }
            }),
        ];

        for envelope in &envelopes {
            let event_type = envelope
                .pointer("/header/event_type")
                .and_then(serde_json::Value::as_str)
                .expect("outer card-action event type");
            assert!(
                ch.handle_card_action_ingress(event_type, envelope.get("event"))
                    .await,
                "card-action envelopes must be consumed before ordinary message dispatch"
            );
            assert!(
                ch.parse_event_payload(envelope).await.is_empty(),
                "card-action envelopes must not produce ChannelMessage values"
            );
        }

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), approved_rx)
                .await
                .expect("authorized callback should resolve")
                .expect("approval sender should stay open"),
            ChannelApprovalResponse::Approve
        );
        let approvals = ch.pending_approvals.lock().await;
        assert!(approvals.contains_key("WRONG001"));
        assert!(approvals.contains_key("OTHER001"));
    }

    #[tokio::test]
    async fn webhook_card_action_authenticates_before_decrypting_and_resolving_approval() {
        use axum::{
            body::{Bytes, to_bytes},
            extract::State,
            http::{HeaderMap, HeaderValue, StatusCode},
        };
        use zeroclaw_api::channel::ChannelApprovalResponse;

        fn signed_headers(body: &[u8], encrypt_key: &str) -> HeaderMap {
            let timestamp = "1720000000";
            let nonce = "test-nonce";
            let mut digest = Sha256::new();
            digest.update(timestamp.as_bytes());
            digest.update(nonce.as_bytes());
            digest.update(encrypt_key.as_bytes());
            digest.update(body);

            let mut headers = HeaderMap::new();
            headers.insert(
                "x-lark-request-timestamp",
                HeaderValue::from_static(timestamp),
            );
            headers.insert("x-lark-request-nonce", HeaderValue::from_static(nonce));
            headers.insert(
                "x-lark-signature",
                HeaderValue::from_str(&hex::encode(digest.finalize())).unwrap(),
            );
            headers
        }

        fn encrypted_body(plaintext: &[u8], encrypt_key: &str) -> Vec<u8> {
            use cbc::cipher::{BlockModeEncrypt, block_padding::Pkcs7};

            let key = Sha256::digest(encrypt_key.as_bytes());
            let iv = [0x42; 16];
            let mut ciphertext = vec![0; plaintext.len() + 16];
            ciphertext[..plaintext.len()].copy_from_slice(plaintext);
            let ciphertext = cbc::Encryptor::<Aes256>::new_from_slices(&key, &iv)
                .unwrap()
                .encrypt_padded::<Pkcs7>(&mut ciphertext, plaintext.len())
                .unwrap();
            let mut encrypted = iv.to_vec();
            encrypted.extend_from_slice(ciphertext);
            serde_json::to_vec(&serde_json::json!({
                "encrypt": base64::engine::general_purpose::STANDARD.encode(encrypted)
            }))
            .unwrap()
        }

        async fn post_card_action(
            state: LarkHttpAppState,
            mut envelope: serde_json::Value,
            authenticate: bool,
        ) -> axum::response::Response {
            if authenticate {
                envelope["header"]["token"] = serde_json::json!("test_verification_token");
            }
            let body = serde_json::to_vec(&envelope).unwrap();
            let headers = HeaderMap::new();
            handle_lark_http_event(State(state), headers, Bytes::from(body)).await
        }

        let mut configured_channel = make_channel();
        configured_channel.encrypt_key = Some("test_encrypt_key".to_string());
        let channel = Arc::new(configured_channel);
        let (approved_tx, approved_rx) = tokio::sync::oneshot::channel();
        let (wrong_chat_tx, _wrong_chat_rx) = tokio::sync::oneshot::channel();
        let (unauthorized_tx, _unauthorized_rx) = tokio::sync::oneshot::channel();
        let (forged_tx, mut forged_rx) = tokio::sync::oneshot::channel();
        let (tampered_tx, mut tampered_rx) = tokio::sync::oneshot::channel();
        let (encrypted_tx, encrypted_rx) = tokio::sync::oneshot::channel();
        {
            let mut approvals = channel.pending_approvals.lock().await;
            for (approval_id, sender, destination) in [
                ("AUTH0001", approved_tx, "oc_origin"),
                ("WRONG001", wrong_chat_tx, "oc_origin"),
                ("OTHER001", unauthorized_tx, "oc_origin"),
                ("FORGED01", forged_tx, "oc_origin"),
                ("TAMPER01", tampered_tx, "oc_origin"),
                ("ENCRYPT1", encrypted_tx, "oc_origin"),
            ] {
                approvals.insert(
                    approval_id.to_string(),
                    PendingApproval {
                        sender,
                        destination: destination.to_string(),
                        message_id: String::new(),
                        tool_name: String::new(),
                        arguments_summary: String::new(),
                    },
                );
            }
        }

        let (tx, mut messages) = tokio::sync::mpsc::channel(1);
        let state = LarkHttpAppState::new(
            "test_verification_token".to_string(),
            Arc::clone(&channel),
            tx,
        );
        let envelope = |approval_id: &str, responder: &str, destination: &str, decision: &str| {
            serde_json::json!({
                "header": { "event_type": "card.action.trigger" },
                "event": {
                    "action": { "value": { "approval_id": approval_id, "decision": decision } },
                    "context": { "open_chat_id": destination },
                    "operator": { "open_id": responder }
                }
            })
        };

        let forged = post_card_action(
            state.clone(),
            envelope("FORGED01", "ou_testuser123", "oc_origin", "approve"),
            false,
        )
        .await;
        assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);
        assert!(matches!(
            forged_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        for (approval_id, responder, destination, decision) in [
            ("OTHER001", "ou_untrusted", "oc_origin", "deny"),
            ("WRONG001", "ou_testuser123", "oc_wrong", "deny"),
            ("AUTH0001", "ou_testuser123", "oc_origin", "approve"),
        ] {
            let response = post_card_action(
                state.clone(),
                envelope(approval_id, responder, destination, decision),
                true,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }

        assert_eq!(approved_rx.await.unwrap(), ChannelApprovalResponse::Approve);
        assert!(
            channel
                .pending_approvals
                .lock()
                .await
                .contains_key("FORGED01")
        );
        assert!(
            channel
                .pending_approvals
                .lock()
                .await
                .contains_key("WRONG001")
        );
        assert!(
            channel
                .pending_approvals
                .lock()
                .await
                .contains_key("OTHER001")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), messages.recv())
                .await
                .is_err(),
            "card actions must not be emitted as ordinary channel messages"
        );

        let tampered_envelope = envelope("TAMPER01", "ou_testuser123", "oc_origin", "approve");
        let mut invalid_padding_body = encrypted_body(
            &serde_json::to_vec(&tampered_envelope).unwrap(),
            "test_encrypt_key",
        );
        let mut invalid_padding_envelope: serde_json::Value =
            serde_json::from_slice(&invalid_padding_body).unwrap();
        let mut ciphertext = base64::engine::general_purpose::STANDARD
            .decode(invalid_padding_envelope["encrypt"].as_str().unwrap())
            .unwrap();
        *ciphertext.last_mut().unwrap() ^= 0xff;
        invalid_padding_envelope["encrypt"] =
            serde_json::json!(base64::engine::general_purpose::STANDARD.encode(ciphertext));
        invalid_padding_body = serde_json::to_vec(&invalid_padding_envelope).unwrap();

        let padding_valid_non_json_body = encrypted_body(b"not JSON", "test_encrypt_key");
        for body in [invalid_padding_body, padding_valid_non_json_body] {
            let response =
                handle_lark_http_event(State(state.clone()), HeaderMap::new(), Bytes::from(body))
                    .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            let response_body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(response_body.as_ref(), b"invalid authentication");
        }
        assert!(matches!(
            tampered_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            channel
                .pending_approvals
                .lock()
                .await
                .contains_key("TAMPER01")
        );

        let encrypted_envelope = envelope("ENCRYPT1", "ou_testuser123", "oc_origin", "approve");
        let encrypted_body = encrypted_body(
            &serde_json::to_vec(&encrypted_envelope).unwrap(),
            "test_encrypt_key",
        );
        let encrypted_response = handle_lark_http_event(
            State(state),
            signed_headers(&encrypted_body, "test_encrypt_key"),
            Bytes::from(encrypted_body),
        )
        .await;
        assert_eq!(encrypted_response.status(), StatusCode::OK);
        assert_eq!(
            encrypted_rx.await.unwrap(),
            ChannelApprovalResponse::Approve
        );
    }

    #[tokio::test]
    async fn unknown_lark_decision_cannot_become_an_operator_denial() {
        // An unrecognized `decision` value used to be mapped to Deny and sent
        // through the pending-approval oneshot. `wait_for_decision` stamps
        // everything it receives from that oneshot as `ApprovalSource::Operator`,
        // so a malformed card action arrived at the gate as "Denied by user."
        // even though no operator decided anything.
        //
        // The approval must be left PENDING so it resolves through the timeout
        // path, which carries runtime provenance.
        let ch = make_channel();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let approval_id = "test-unknown-decision".to_string();
        ch.pending_approvals.lock().await.insert(
            approval_id.clone(),
            PendingApproval {
                sender: tx,
                destination: String::new(),
                message_id: String::new(),
                tool_name: String::new(),
                arguments_summary: String::new(),
            },
        );

        let event = serde_json::json!({
            "action": {
                "tag": "button",
                "value": { "approval_id": approval_id, "decision": "sudo-make-me-a-sandwich" }
            }
        });
        let outcome = ch.handle_card_action_event(&event).await;
        assert!(
            outcome.is_err(),
            "an unknown decision must be rejected, not silently accepted"
        );

        // Nothing was sent: the receiver is still empty and still open, so the
        // gate will see a runtime-sourced timeout rather than an operator Deny.
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "no decision may be delivered for an unrecognized card action"
        );
        assert!(
            ch.pending_approvals.lock().await.contains_key(&approval_id),
            "the approval must stay pending so it resolves with runtime provenance"
        );
    }

    #[tokio::test]
    async fn handle_card_action_event_for_unknown_approval_is_not_an_error() {
        let ch = make_channel();
        let event = serde_json::json!({
            "action": {
                "value": { "approval_id": "never-existed", "decision": "deny" }
            }
        });
        // Unknown approval IDs are dropped silently (info-log only); the
        // handler must NOT propagate an error to the caller, since stray
        // clicks (resent after restart) are routine.
        ch.handle_card_action_event(&event)
            .await
            .expect("unknown approval id should not error");
    }
    #[tokio::test]
    async fn pending_approval_requires_allowed_user_and_origin_chat() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let ch = make_channel();
        let approval_id = "approval-test".to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        ch.pending_approvals.lock().await.insert(
            approval_id.clone(),
            PendingApproval {
                sender: tx,
                destination: "oc_origin".to_string(),
                message_id: String::new(),
                tool_name: String::new(),
                arguments_summary: String::new(),
            },
        );

        for decision in ["approve", "deny", "always"] {
            let event = serde_json::json!({
                "action": { "value": { "approval_id": approval_id, "decision": decision } },
                "context": { "open_chat_id": "oc_origin" },
                "operator": { "open_id": "ou_other" }
            });
            ch.handle_card_action_event(&event).await.unwrap();
            assert!(ch.pending_approvals.lock().await.contains_key(&approval_id));
        }

        let wrong_chat = serde_json::json!({
            "action": { "value": { "approval_id": approval_id, "decision": "approve" } },
            "context": { "open_chat_id": "oc_other" },
            "operator": { "open_id": "ou_testuser123" }
        });
        ch.handle_card_action_event(&wrong_chat).await.unwrap();
        assert!(ch.pending_approvals.lock().await.contains_key(&approval_id));

        let authorized = serde_json::json!({
            "action": { "value": { "approval_id": approval_id, "decision": "always" } },
            "context": { "open_chat_id": "oc_origin" },
            "operator": { "open_id": "ou_testuser123" }
        });
        ch.handle_card_action_event(&authorized).await.unwrap();
        assert_eq!(rx.await.unwrap(), ChannelApprovalResponse::AlwaysApprove);
        assert!(ch.pending_approvals.lock().await.is_empty());
    }
    async fn mount_lark_token_and_send_mocks(
        mock_server: &wiremock::MockServer,
        receive_id_type: &'static str,
    ) {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(mock_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/im/v1/messages"))
            .and(query_param("receive_id_type", receive_id_type))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "message_id": "om_test_message_id" }
            })))
            .expect(1)
            .mount(mock_server)
            .await;
    }

    #[tokio::test]
    async fn request_approval_registers_before_send_so_early_callback_resolves() {
        use std::time::Duration;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};
        use zeroclaw_api::channel::{
            ApprovalSource, ChannelApprovalRequest, ChannelApprovalResponse,
        };

        let mock_server = wiremock::MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/messages"))
            .and(query_param("receive_id_type", "chat_id"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(800))
                    .set_body_json(serde_json::json!({
                        "code": 0,
                        "data": { "message_id": "om_early_callback" }
                    })),
            )
            .expect(1)
            .mount(&mock_server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(mock_server.uri());
        ch.approval_timeout_secs = 5;
        let ch = Arc::new(ch);
        let request_fut = {
            let ch = Arc::clone(&ch);
            async move {
                ch.request_approval_attributed(
                    "oc_test_chat",
                    &ChannelApprovalRequest {
                        strict_session_prompt_approval: false,
                        tool_name: "demo_tool".to_string(),
                        arguments_summary: "demo args".to_string(),
                        raw_arguments: None,
                        position: None,
                        thread_ts: None,
                    },
                )
                .await
            }
        };
        let callback_fut = {
            let ch = Arc::clone(&ch);
            async move {
                let approval_id = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if let Some(id) = ch.pending_approvals.lock().await.keys().next().cloned() {
                            return id;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("pending approval must be registered before the send returns");
                ch.handle_card_action_event(&serde_json::json!({
                    "action": { "value": { "approval_id": approval_id, "decision": "approve" } },
                    "context": { "open_chat_id": "oc_test_chat" },
                    "operator": { "open_id": "ou_testuser123" }
                }))
                .await
                .expect("early callback should resolve the already-registered approval");
            }
        };

        let (request_result, ()) = tokio::join!(request_fut, callback_fut);
        let attributed = request_result
            .expect("request_approval should succeed")
            .expect("approval response");
        assert_eq!(attributed.response, ChannelApprovalResponse::Approve);
        assert_eq!(attributed.source, ApprovalSource::Operator);
        assert!(ch.pending_approvals.lock().await.is_empty());
    }

    async fn assert_send_body_matches_recipient_and_text(
        mock_server: &wiremock::MockServer,
        expected_receive_id_type: &str,
        expected_recipient: &str,
        expected_text: &str,
    ) {
        let requests = mock_server
            .received_requests()
            .await
            .expect("mock server should record requests");
        let send_request = requests
            .iter()
            .find(|r| r.url.path() == "/im/v1/messages")
            .expect("expected at least one POST /im/v1/messages");
        assert_eq!(
            send_request.url.query(),
            Some(format!("receive_id_type={expected_receive_id_type}").as_str()),
            "send URL must carry the expected receive_id_type query param"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&send_request.body).expect("send body should be valid JSON");
        assert_eq!(
            body["receive_id"].as_str(),
            Some(expected_recipient),
            "receive_id must match the SendMessage recipient; full body: {body}"
        );
        assert_eq!(
            body["msg_type"].as_str(),
            Some("interactive"),
            "msg_type must be 'interactive'; full body: {body}"
        );
        let content_str = body["content"]
            .as_str()
            .expect("content must be a JSON string per Lark interactive-card spec");
        assert!(
            content_str.contains(expected_text),
            "card content should embed the message text {expected_text:?}; got: {content_str}"
        );
    }

    #[tokio::test]
    async fn lark_send_via_from_config_emits_post_to_messages_endpoint() {
        let mock_server = wiremock::MockServer::start().await;
        mount_lark_token_and_send_mocks(&mock_server, "chat_id").await;

        let config = zeroclaw_config::schema::LarkConfig {
            enabled: true,
            use_feishu: false,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            approval_timeout_secs: 300,
            ..Default::default()
        };
        let mut ch = LarkChannel::from_config(&config, "test_alias", resolver_from(vec![]));
        ch.api_base_override = Some(mock_server.uri());

        assert_eq!(
            ch.name(),
            "lark",
            "use_feishu=false must keep the channel identity as 'lark'"
        );

        let message = SendMessage::new("hi from cron", "oc_test_chat_id");
        Channel::send(&ch, &message)
            .await
            .expect("Channel::send should succeed against mocked Lark endpoint");

        assert_send_body_matches_recipient_and_text(
            &mock_server,
            "chat_id",
            "oc_test_chat_id",
            "hi from cron",
        )
        .await;
    }

    #[tokio::test]
    async fn feishu_send_via_from_config_emits_post_to_messages_endpoint() {
        let mock_server = wiremock::MockServer::start().await;
        mount_lark_token_and_send_mocks(&mock_server, "chat_id").await;

        let config = zeroclaw_config::schema::LarkConfig {
            enabled: true,
            use_feishu: true,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            approval_timeout_secs: 300,
            ..Default::default()
        };
        let mut ch = LarkChannel::from_config(&config, "test_alias", resolver_from(vec![]));
        ch.api_base_override = Some(mock_server.uri());

        assert_eq!(
            ch.name(),
            "lark",
            "use_feishu=true still uses 'lark' as routing identity — \
             use_feishu only selects the API endpoint"
        );

        let message = SendMessage::new("hi from cron", "oc_test_chat_id");
        Channel::send(&ch, &message)
            .await
            .expect("Channel::send should succeed against mocked Feishu endpoint");

        assert_send_body_matches_recipient_and_text(
            &mock_server,
            "chat_id",
            "oc_test_chat_id",
            "hi from cron",
        )
        .await;
    }

    #[tokio::test]
    async fn lark_send_uses_open_id_for_open_id_recipient() {
        let mock_server = wiremock::MockServer::start().await;
        mount_lark_token_and_send_mocks(&mock_server, "open_id").await;

        let config = zeroclaw_config::schema::LarkConfig {
            enabled: true,
            use_feishu: false,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            approval_timeout_secs: 300,
            ..Default::default()
        };
        let mut ch = LarkChannel::from_config(&config, "test_alias", resolver_from(vec![]));
        ch.api_base_override = Some(mock_server.uri());

        let message = SendMessage::new("hi from cron", "ou_test_user_id");
        Channel::send(&ch, &message)
            .await
            .expect("Channel::send should succeed for an open_id recipient");

        assert_send_body_matches_recipient_and_text(
            &mock_server,
            "open_id",
            "ou_test_user_id",
            "hi from cron",
        )
        .await;
    }

    #[tokio::test]
    async fn lark_send_uploads_workspace_image_marker_after_text() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};

        let mock_server = wiremock::MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/images"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "image_key": "img_test_key" }
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/messages"))
            .and(query_param("receive_id_type", "chat_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "message_id": "om_test_message_id" }
            })))
            .expect(2)
            .mount(&mock_server)
            .await;

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("photo.png"), b"\x89PNG\r\n\x1a\n")
            .expect("write image");
        let config = zeroclaw_config::schema::LarkConfig {
            enabled: true,
            use_feishu: false,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            approval_timeout_secs: 300,
            ..Default::default()
        };
        let mut ch = LarkChannel::from_config(&config, "test_alias", resolver_from(vec![]))
            .with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(mock_server.uri());

        let message = SendMessage::new("caption [IMAGE:photo.png]", "oc_test_chat_id");
        Channel::send(&ch, &message)
            .await
            .expect("Channel::send should upload and send image marker");

        let requests = mock_server
            .received_requests()
            .await
            .expect("mock server should record requests");
        let send_bodies = requests
            .iter()
            .filter(|request| request.url.path() == "/im/v1/messages")
            .map(|request| {
                serde_json::from_slice::<serde_json::Value>(&request.body)
                    .expect("send body should be valid JSON")
            })
            .collect::<Vec<_>>();

        assert!(
            send_bodies.iter().any(|body| {
                body["msg_type"].as_str() == Some("interactive")
                    && body["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("caption"))
            }),
            "expected one interactive card send with caption; bodies: {send_bodies:?}"
        );
        let image_send = send_bodies
            .iter()
            .find(|body| body["msg_type"].as_str() == Some("image"))
            .expect("expected image send body");
        assert_eq!(image_send["receive_id"].as_str(), Some("oc_test_chat_id"));
        let content = image_send["content"]
            .as_str()
            .expect("image content should be a JSON string");
        let content_json: serde_json::Value =
            serde_json::from_str(content).expect("image content should parse as JSON");
        assert_eq!(content_json["image_key"].as_str(), Some("img_test_key"));
    }

    /// With inline attachments off, markers reach the chat as card text:
    /// nothing is resolved or uploaded, so a marker that would be refused
    /// does not fail the send either.
    #[tokio::test]
    async fn lark_send_without_inline_attachments_sends_markers_as_text() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("photo.png"), b"\x89PNG\r\n\x1a\n")
            .expect("write image");
        let config = zeroclaw_config::schema::LarkConfig {
            enabled: true,
            use_feishu: false,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            approval_timeout_secs: 300,
            ..Default::default()
        };

        for (content, workspace_dir) in [
            (
                "caption [IMAGE:photo.png]",
                Some(workspace.path().to_path_buf()),
            ),
            (
                "see [FILE:file:///etc/passwd] and [DOCUMENT:../escape.txt]",
                None,
            ),
        ] {
            let mock_server = wiremock::MockServer::start().await;
            mount_lark_token_and_send_mocks(&mock_server, "chat_id").await;
            for upload_path in ["/im/v1/images", "/im/v1/files"] {
                Mock::given(method("POST"))
                    .and(path(upload_path))
                    .respond_with(ResponseTemplate::new(500))
                    .expect(0)
                    .mount(&mock_server)
                    .await;
            }

            let mut ch = LarkChannel::from_config(&config, "test_alias", resolver_from(vec![]));
            if let Some(dir) = workspace_dir {
                ch = ch.with_workspace_dir(dir);
            }
            ch.api_base_override = Some(mock_server.uri());

            let message =
                SendMessage::new(content, "oc_test_chat_id").with_inline_attachments(false);
            Channel::send(&ch, &message)
                .await
                .unwrap_or_else(|err| panic!("{content}: {err}"));

            let requests = mock_server
                .received_requests()
                .await
                .expect("mock server should record requests");
            let send_bodies = requests
                .iter()
                .filter(|request| request.url.path() == "/im/v1/messages")
                .map(|request| {
                    serde_json::from_slice::<serde_json::Value>(&request.body)
                        .expect("send body should be valid JSON")
                })
                .collect::<Vec<_>>();
            assert_eq!(send_bodies.len(), 1, "{content}: {send_bodies:?}");
            assert_eq!(send_bodies[0]["msg_type"].as_str(), Some("interactive"));
            assert!(
                send_bodies[0]["content"]
                    .as_str()
                    .is_some_and(|card| card.contains(content)),
                "{content}: {send_bodies:?}"
            );
        }
    }

    #[tokio::test]
    async fn lark_send_uploads_workspace_document_marker_as_file_message() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, ResponseTemplate};

        let mock_server = wiremock::MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "file_key": "file_test_key" }
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/messages"))
            .and(query_param("receive_id_type", "chat_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "message_id": "om_test_message_id" }
            })))
            .expect(2)
            .mount(&mock_server)
            .await;

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("brief.txt"), b"brief").expect("write document");
        let config = zeroclaw_config::schema::LarkConfig {
            enabled: true,
            use_feishu: false,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            approval_timeout_secs: 300,
            ..Default::default()
        };
        let mut ch = LarkChannel::from_config(&config, "test_alias", resolver_from(vec![]))
            .with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(mock_server.uri());

        let message = SendMessage::new("see attached [DOCUMENT:brief.txt]", "oc_test_chat_id");
        Channel::send(&ch, &message)
            .await
            .expect("Channel::send should upload and send document marker");

        let requests = mock_server
            .received_requests()
            .await
            .expect("mock server should record requests");
        let send_bodies = requests
            .iter()
            .filter(|request| request.url.path() == "/im/v1/messages")
            .map(|request| {
                serde_json::from_slice::<serde_json::Value>(&request.body)
                    .expect("send body should be valid JSON")
            })
            .collect::<Vec<_>>();

        let file_send = send_bodies
            .iter()
            .find(|body| body["msg_type"].as_str() == Some("file"))
            .expect("expected file send body");
        assert_eq!(file_send["receive_id"].as_str(), Some("oc_test_chat_id"));
        let content = file_send["content"]
            .as_str()
            .expect("file content should be a JSON string");
        let content_json: serde_json::Value =
            serde_json::from_str(content).expect("file content should parse as JSON");
        assert_eq!(content_json["file_key"].as_str(), Some("file_test_key"));
    }

    #[tokio::test]
    async fn lark_finalize_draft_cleans_marker_text_and_sends_media() {
        use wiremock::matchers::{method, path, path_regex, query_param};
        use wiremock::{Mock, ResponseTemplate};

        let mock_server = wiremock::MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "test-tenant-token",
                "expire": 7200
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/images"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "image_key": "draft_img_key" }
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("PATCH"))
            .and(path_regex("/im/v1/messages/om_draft_media"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "code": 0 })),
            )
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/im/v1/messages"))
            .and(query_param("receive_id_type", "chat_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "message_id": "om_test_message_id" }
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::write(workspace.path().join("draft.png"), b"\x89PNG\r\n\x1a\n")
            .expect("write image");
        let mut ch = make_channel()
            .with_streaming(StreamMode::Partial, 500)
            .with_workspace_dir(workspace.path().to_path_buf());
        ch.api_base_override = Some(mock_server.uri());

        ch.finalize_draft(
            "oc_test_chat_id",
            "om_draft_media",
            "final caption [IMAGE:draft.png]",
            false,
        )
        .await
        .expect("finalize_draft should clean text and send image");

        let requests = mock_server
            .received_requests()
            .await
            .expect("mock server should record requests");
        let patch = requests
            .iter()
            .find(|request| request.method.as_str() == "PATCH")
            .expect("expected draft PATCH");
        let patch_body = String::from_utf8_lossy(&patch.body);
        assert!(patch_body.contains("final caption"));
        assert!(
            !patch_body.contains("[IMAGE:"),
            "final draft body must not leak marker text: {patch_body}"
        );
        let image_send = requests
            .iter()
            .filter(|request| request.url.path() == "/im/v1/messages")
            .map(|request| {
                serde_json::from_slice::<serde_json::Value>(&request.body)
                    .expect("send body should be valid JSON")
            })
            .find(|body| body["msg_type"].as_str() == Some("image"))
            .expect("expected image send after draft finalization");
        let content = image_send["content"]
            .as_str()
            .expect("image content should be a JSON string");
        let content_json: serde_json::Value =
            serde_json::from_str(content).expect("image content should parse as JSON");
        assert_eq!(content_json["image_key"].as_str(), Some("draft_img_key"));
    }

    #[test]
    fn unicode_to_lark_emoji_type_covers_known_noreply_emojis() {
        assert_eq!(unicode_to_lark_emoji_type("👍"), Some("THUMBSUP"));
        assert_eq!(unicode_to_lark_emoji_type("🚫"), Some("No"));
        assert_eq!(unicode_to_lark_emoji_type("⚠️"), Some("Alarm"));
        assert_eq!(unicode_to_lark_emoji_type("👀"), Some("GLANCE"));
        assert_eq!(unicode_to_lark_emoji_type("✅"), Some("DONE"));
        assert_eq!(unicode_to_lark_emoji_type("🎉"), Some("PARTY"));
        assert_eq!(unicode_to_lark_emoji_type("🙉"), None);
        assert_ne!(unicode_to_lark_emoji_type("🚫"), Some("NO"));
    }

    #[tokio::test]
    async fn lark_inbound_channel_message_id_is_om_xxx_not_uuid() {
        let ch = make_channel();
        let om_id = "om_ack_reaction_compat_xyz";
        let payload = serde_json::json!({
            "header": {
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": {
                        "open_id": "ou_testuser123"
                    }
                },
                "message": {
                    "message_id": om_id,
                    "message_type": "text",
                    "content": "{\"text\":\"ack test\"}",
                    "chat_id": "oc_chat123",
                    "chat_type": "p2p",
                    "create_time": "1699999999000"
                }
            }
        });

        let msgs = ch.parse_event_payload_async(&payload).await;
        assert_eq!(msgs.len(), 1);
        assert_eq!(
            msgs[0].id, om_id,
            "ChannelMessage.id must equal the Feishu om_xxx message_id; \
             otherwise add_reaction returns 99992354 (id not exist). \
             Got: {:?}",
            msgs[0].id
        );

        // Belt-and-suspenders: explicitly assert msg.id is NOT a
        // UUID-v4 shape (8-4-4-4-12 hex with hyphens). Future "let's
        // just use UUID" PRs will fail this and prompt a re-read.
        fn looks_like_uuid_v4(s: &str) -> bool {
            let bytes = s.as_bytes();
            if bytes.len() != 36 {
                return false;
            }
            for (i, &b) in bytes.iter().enumerate() {
                let is_hyphen_pos = i == 8 || i == 13 || i == 18 || i == 23;
                if is_hyphen_pos {
                    if b != b'-' {
                        return false;
                    }
                } else if !b.is_ascii_hexdigit() {
                    return false;
                }
            }
            true
        }
        assert!(
            !looks_like_uuid_v4(&msgs[0].id),
            "ChannelMessage.id must NOT be a UUID-v4 shape — Feishu \
             add_reaction requires the native om_xxx open_message_id. \
             Got: {:?}",
            msgs[0].id
        );
    }

    #[tokio::test]
    async fn remove_reaction_caches_id_from_add_and_deletes() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-rm-ok",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let post_mock = Mock::given(method("POST"))
            .and(path_regex("/im/v1/messages/om_test/reactions$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "reaction_id": "r_xyz",
                    "operator": { "operator_id": "cli_test", "operator_type": "app" },
                    "action_time": "1700000000000",
                    "reaction_type": { "emoji_type": "GLANCE" }
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let delete_mock = Mock::given(method("DELETE"))
            .and(path_regex("/im/v1/messages/om_test/reactions/r_xyz$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "code": 0 })),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        ch.add_reaction("oc_chat", "om_test", "\u{1F440}")
            .await
            .expect("add_reaction should succeed");
        ch.remove_reaction("oc_chat", "om_test", "\u{1F440}")
            .await
            .expect("remove_reaction should succeed");

        let cache = ch.reaction_ids.lock().await;
        assert!(
            cache.is_empty(),
            "reaction_ids cache should be empty after remove, got {} entries",
            cache.len()
        );

        drop(post_mock);
        drop(delete_mock);
    }

    #[tokio::test]
    async fn remove_reaction_silent_on_cache_miss() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-rm-miss",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let delete_mock = Mock::given(method("DELETE"))
            .and(path_regex("/im/v1/messages/.*/reactions/.*"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        ch.remove_reaction("oc_chat", "om_never_added", "\u{1F440}")
            .await
            .expect("cache miss must not error");

        drop(delete_mock);
    }

    #[tokio::test]
    async fn remove_reaction_tolerates_server_stale_codes() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-rm-stale",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path_regex("/im/v1/messages/om_stale/reactions$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "reaction_id": "r_stale",
                    "operator": { "operator_id": "cli_test", "operator_type": "app" },
                    "action_time": "1700000000000",
                    "reaction_type": { "emoji_type": "GLANCE" }
                }
            })))
            .mount(&server)
            .await;

        let delete_mock = Mock::given(method("DELETE"))
            .and(path_regex("/im/v1/messages/om_stale/reactions/r_stale$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 231_007,
                "msg": "operator has no permission to delete this reaction"
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        ch.add_reaction("oc_chat", "om_stale", "\u{1F440}")
            .await
            .expect("add_reaction should succeed");
        ch.remove_reaction("oc_chat", "om_stale", "\u{1F440}")
            .await
            .expect("stale-state code must not propagate as error");

        let cache = ch.reaction_ids.lock().await;
        assert!(
            cache.is_empty(),
            "reaction_ids cache should be empty after stale-state DELETE"
        );

        drop(delete_mock);
    }

    #[tokio::test]
    async fn add_reaction_caches_glance_under_unicode_key() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-glance",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let post_mock = Mock::given(method("POST"))
            .and(path_regex("/im/v1/messages/om_glance/reactions$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "reaction_id": "r_glance_xyz",
                    "operator": { "operator_id": "cli_test", "operator_type": "app" },
                    "action_time": "1700000000000",
                    "reaction_type": { "emoji_type": "GLANCE" }
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        ch.add_reaction("oc_chat", "om_glance", "\u{1F440}")
            .await
            .expect("add_reaction should succeed");

        let cache = ch.reaction_ids.lock().await;
        let stored = cache
            .get(&("om_glance".to_string(), "\u{1F440}".to_string()))
            .cloned();
        assert_eq!(
            stored.as_deref(),
            Some("r_glance_xyz"),
            "reaction_id must be cached under unicode 👀 key, got {stored:?}"
        );
        assert!(
            cache
                .get(&("om_glance".to_string(), "GLANCE".to_string()))
                .is_none(),
            "reaction_id must NOT be cached under Feishu emoji_type 'GLANCE'"
        );

        drop(post_mock);
    }

    #[tokio::test]
    async fn lark_inbound_ack_lifecycle_swaps_glance_to_done_with_no_orphan() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-lifecycle",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        // POST 👀 (GLANCE) — must be invoked EXACTLY once.
        // If a regression re-adds a Lark-local fast-ack spawn alongside
        // the generic orchestrator add_reaction call, this mock would see
        // a second POST and the assertion below would fail.
        let post_glance_mock = Mock::given(method("POST"))
            .and(path_regex("/im/v1/messages/om_lifecycle/reactions$"))
            .and(wiremock::matchers::body_string_contains("GLANCE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "reaction_id": "r_glance_lifecycle",
                    "operator": { "operator_id": "cli_test", "operator_type": "app" },
                    "action_time": "1700000000000",
                    "reaction_type": { "emoji_type": "GLANCE" }
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        // DELETE on the cached GLANCE reaction_id — must be invoked
        // EXACTLY once. Cache-miss path would silently skip the DELETE
        // (see `remove_reaction` doc) and this expect(1) would fail.
        let delete_glance_mock = Mock::given(method("DELETE"))
            .and(path_regex(
                "/im/v1/messages/om_lifecycle/reactions/r_glance_lifecycle$",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "code": 0 })),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        // POST ✅ (DONE) — must be invoked EXACTLY once.
        let post_done_mock = Mock::given(method("POST"))
            .and(path_regex("/im/v1/messages/om_lifecycle/reactions$"))
            .and(wiremock::matchers::body_string_contains("DONE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "reaction_id": "r_done_lifecycle",
                    "operator": { "operator_id": "cli_test", "operator_type": "app" },
                    "action_time": "1700000000001",
                    "reaction_type": { "emoji_type": "DONE" }
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        // Drive the lifecycle through the public Channel trait — the
        // same surface the generic orchestrator uses in production.
        ch.add_reaction("oc_chat", "om_lifecycle", "\u{1F440}")
            .await
            .expect("add 👀 should succeed");
        ch.remove_reaction("oc_chat", "om_lifecycle", "\u{1F440}")
            .await
            .expect("remove 👀 should succeed");
        ch.add_reaction("oc_chat", "om_lifecycle", "\u{2705}")
            .await
            .expect("add ✅ should succeed");

        // Cache shape: ✅ present, 👀 gone, no orphans.
        let cache = ch.reaction_ids.lock().await;
        assert_eq!(
            cache.len(),
            1,
            "after lifecycle the cache must contain exactly 1 entry (✅), got {}: {:?}",
            cache.len(),
            cache.keys().collect::<Vec<_>>()
        );
        assert!(
            cache
                .get(&("om_lifecycle".to_string(), "\u{1F440}".to_string()))
                .is_none(),
            "the 👀 entry must be gone after remove_reaction; \
             orphan presence indicates a parallel ack path bypassed the cache"
        );
        assert_eq!(
            cache
                .get(&("om_lifecycle".to_string(), "\u{2705}".to_string()))
                .map(String::as_str),
            Some("r_done_lifecycle"),
            "✅ reaction_id must be cached under its unicode key"
        );

        // Mock-scope drop verifies the .expect(N) counts. A regression
        // that POSTs 👀 twice (fast-ack + generic) makes post_glance_mock
        // fail with 'received 2 requests, expected 1'.
        drop(post_glance_mock);
        drop(delete_glance_mock);
        drop(post_done_mock);
    }

    #[tokio::test]
    async fn lark_fast_ack_and_generic_path_dedupe_on_cache_hit() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path_regex("/auth/v3/tenant_access_token/internal"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "tenant_access_token": "t-dedupe",
                "expire": 7200
            })))
            .mount(&server)
            .await;

        let post_glance_mock = Mock::given(method("POST"))
            .and(path_regex("/im/v1/messages/om_dedupe/reactions$"))
            .and(wiremock::matchers::body_string_contains("GLANCE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "reaction_id": "r_dedupe_fast_ack",
                    "operator": { "operator_id": "cli_test", "operator_type": "app" },
                    "action_time": "1700000000000",
                    "reaction_type": { "emoji_type": "GLANCE" }
                }
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        // DELETE on the cached reaction_id from the FAST-ACK POST — proves
        // that fast-ack's reaction_id survived through the dedupe path
        // and is still usable for cleanup.
        let delete_glance_mock = Mock::given(method("DELETE"))
            .and(path_regex(
                "/im/v1/messages/om_dedupe/reactions/r_dedupe_fast_ack$",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "code": 0 })),
            )
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut ch = make_channel();
        ch.api_base_override = Some(server.uri());

        // Step 1: fast-ack POSTs 👀 and writes (om_dedupe, "👀") → R1.
        ch.add_reaction("oc_chat", "om_dedupe", "\u{1F440}")
            .await
            .expect("fast-ack add 👀 should succeed");

        // Sanity: cache populated.
        {
            let cache = ch.reaction_ids.lock().await;
            assert_eq!(
                cache
                    .get(&("om_dedupe".to_string(), "\u{1F440}".to_string()))
                    .map(String::as_str),
                Some("r_dedupe_fast_ack"),
                "fast-ack must populate cache under unicode 👀 key"
            );
        }

        ch.add_reaction("oc_chat", "om_dedupe", "\u{1F440}")
            .await
            .expect("generic-path add 👀 must be cache-hit no-op, not error");

        // Cache must still hold the SAME reaction_id from the fast-ack —
        // the dedupe path must not overwrite it.
        {
            let cache = ch.reaction_ids.lock().await;
            assert_eq!(
                cache
                    .get(&("om_dedupe".to_string(), "\u{1F440}".to_string()))
                    .map(String::as_str),
                Some("r_dedupe_fast_ack"),
                "cache value must remain the fast-ack reaction_id after dedupe \
                 (no overwrite)"
            );
        }

        ch.remove_reaction("oc_chat", "om_dedupe", "\u{1F440}")
            .await
            .expect("remove 👀 should DELETE the fast-ack reaction_id");

        // Cache must be empty after remove.
        {
            let cache = ch.reaction_ids.lock().await;
            assert!(
                cache.is_empty(),
                "cache must be empty after remove_reaction, got {} entries",
                cache.len()
            );
        }

        drop(post_glance_mock);
        drop(delete_glance_mock);
    }

    #[test]
    fn lark_receive_id_type_for_maps_by_prefix() {
        // The bug this fixes: sending to an ou_ open_id under a hardcoded
        // chat_id type made Lark reject with 230001 invalid receive_id.
        assert_eq!(lark_receive_id_type_for("ou_89a84151d20fe403"), "open_id");
        assert_eq!(lark_receive_id_type_for("oc_4b82b8d4c677107c"), "chat_id");
        assert_eq!(lark_receive_id_type_for("on_uniontestid"), "union_id");
        assert_eq!(lark_receive_id_type_for("alice@example.com"), "email");
        // Bare/unknown ids keep the historical chat_id default.
        assert_eq!(lark_receive_id_type_for("bare_chat_id"), "chat_id");
    }
}

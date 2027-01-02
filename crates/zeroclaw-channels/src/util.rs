/// Preview cleanup is optional and bounded. It must not turn a dropped final
/// into an error that the orchestrator could retry through another modality.
pub(crate) async fn cancel_draft_best_effort(
    channel: &dyn zeroclaw_api::channel::Channel,
    recipient: &str,
    message_id: &str,
) {
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        channel.cancel_draft(recipient, message_id),
    )
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            ::zeroclaw_log::record!(WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"error": zeroclaw_runtime::security::scrub(&error.to_string())})),
                "Draft preview cleanup failed"
            );
        }
        Err(_) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Draft preview cleanup timed out"
            );
        }
    }
}

#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
use std::{collections::HashMap, sync::Arc};

/// Removes a pending approval if its requesting future is cancelled.
///
/// The guard is armed immediately after registration. Normal cleanup removes
/// the entry before disarming so cancellation while waiting for the map lock
/// cannot leave a stale token behind.
#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
pub(crate) struct PendingApprovalGuard<V: Send + 'static> {
    pending: Arc<tokio::sync::Mutex<HashMap<String, V>>>,
    token: Option<String>,
}

#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
impl<V: Send + 'static> PendingApprovalGuard<V> {
    pub(crate) fn new(pending: Arc<tokio::sync::Mutex<HashMap<String, V>>>, token: String) -> Self {
        Self {
            pending,
            token: Some(token),
        }
    }

    /// The inbound handler removed the entry, or cleanup removed it normally.
    pub(crate) fn disarm(&mut self) {
        self.token = None;
    }

    /// Remove the pending entry before disarming the cancellation guard.
    pub(crate) async fn remove(&mut self) {
        let Some(token) = self.token.as_deref() else {
            return;
        };
        self.pending.lock().await.remove(token);
        self.token = None;
    }
}

#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram"
))]
impl<V: Send + 'static> Drop for PendingApprovalGuard<V> {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        let pending = Arc::clone(&self.pending);
        let removed = if let Ok(mut entries) = pending.try_lock() {
            entries.remove(&token);
            true
        } else {
            false
        };
        if removed {
            return;
        }
        zeroclaw_spawn::spawn!(async move {
            pending.lock().await.remove(&token);
        });
    }
}

#[cfg(any(feature = "channel-slack", feature = "channel-telegram"))]
use zeroclaw_api::channel::ProgressEvent;

#[cfg(any(feature = "channel-slack", feature = "channel-telegram"))]
pub(crate) fn lifecycle_progress_fluent_key(event: ProgressEvent) -> &'static str {
    match event {
        ProgressEvent::Received => "channel-runtime-progress-received",
        ProgressEvent::Planning => "channel-runtime-progress-planning",
        ProgressEvent::WaitingOnModel => "channel-runtime-progress-waiting-on-model",
        ProgressEvent::RunningTool => "channel-runtime-progress-running-tool",
        ProgressEvent::CompactingContext => "channel-runtime-progress-compacting-context",
        ProgressEvent::FinalizingResponse => "channel-runtime-progress-finalizing-response",
    }
}

#[cfg(any(feature = "channel-slack", feature = "channel-telegram"))]
pub(crate) fn localized_lifecycle_progress(event: ProgressEvent) -> String {
    zeroclaw_runtime::i18n::get_required_cli_string(lifecycle_progress_fluent_key(event))
}

/// Truncate a string to `max_chars` Unicode characters, appending "..." if truncated.
pub fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().nth(max_chars).is_none() {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_chars).collect();
    format!("{}...", truncated.trim_end())
}

/// Returns the largest UTF-8 character boundary at or before `max_bytes`.
///
/// This compatibility wrapper preserves the previously exported helper while
/// directing new callers to the standard-library implementation.
#[deprecated(since = "0.8.4", note = "use str::floor_char_boundary instead")]
pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    // Keep downstream callers source-compatible without retaining duplicate boundary logic.
    s.floor_char_boundary(max_bytes)
}

/// Check a marker path before resolving it on disk. Returns the candidate and
/// its lexically normalized path relative to the workspace. Callers resolving
/// the candidate must also check canonical containment for symlinks.
#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-lark",
    feature = "channel-matrix",
    feature = "channel-qq",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    feature = "whatsapp-web"
))]
pub(crate) fn check_workspace_attachment_path(
    target: &std::path::Path,
    workspace: &std::path::Path,
    workspace_canon: &std::path::Path,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    use std::path::{Component, Path, Prefix};
    use zeroclaw_config::paths::normalize_lexical;

    // Reject Windows network and device spellings even where Path treats
    // backslashes as filename characters. Allow verbatim disk paths.
    let raw = target.as_os_str().as_encoded_bytes();
    let has_namespace_prefix = matches!(raw, [b'\\' | b'/', b'\\' | b'/', ..]);
    let is_verbatim_disk = matches!(
        raw,
        [b'\\', b'\\', b'?', b'\\', drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()
    );
    if has_namespace_prefix && !is_verbatim_disk {
        return None;
    }

    let has_local_prefix = |path: &Path| {
        !matches!(path.components().next(), Some(Component::Prefix(prefix))
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    };
    if !has_local_prefix(target) {
        return None;
    }
    let candidate = workspace_canon.join(target);
    if !has_local_prefix(&candidate) {
        return None;
    }

    let normalized = normalize_lexical(&candidate);
    let workspace_norm = normalize_lexical(workspace);
    let relative = [workspace_canon, &workspace_norm]
        .into_iter()
        .filter(|root| root.is_absolute())
        .find_map(|root| {
            if let Ok(relative) = normalized.strip_prefix(root) {
                return Some(relative);
            }
            #[cfg(windows)]
            {
                // Canonical paths use a verbatim drive prefix. Compare the
                // drive and remaining components to accept either spelling.
                let drive = |component| match component {
                    Some(Component::Prefix(prefix)) => match prefix.kind() {
                        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter),
                        _ => None,
                    },
                    _ => None,
                };
                let mut target = normalized.components();
                let mut root = root.components();
                if drive(target.next())? == drive(root.next())?
                    && root.all(|component| target.next() == Some(component))
                {
                    return Some(target.as_path());
                }
            }
            None
        })?;
    Some((candidate, relative.to_path_buf()))
}

#[cfg(any(test, feature = "channel-qq", feature = "channel-telegram"))]
pub(crate) struct OpenedWorkspaceAttachment {
    pub file_name: String,
    pub bytes: Vec<u8>,
}

/// Open a local attachment strictly relative to `workspace_dir` using a
/// capability-scoped `cap_std::fs::Dir` handle, verify it is a regular file
/// before and after opening (preventing FIFO blocking and TOCTOU swaps below
/// the workspace root), and read its bytes directly from that handle while
/// enforcing `max_bytes`.
#[cfg(any(test, feature = "channel-qq", feature = "channel-telegram"))]
pub(crate) fn read_workspace_attachment_limited(
    workspace_dir: Option<&std::path::Path>,
    raw_target: &str,
    max_bytes: u64,
) -> anyhow::Result<OpenedWorkspaceAttachment> {
    use anyhow::Context;
    use cap_std::ambient_authority;
    use cap_std::fs::Dir;
    use std::io::Read;
    use std::path::Path;

    let workspace_dir = workspace_dir.ok_or_else(|| {
        anyhow::Error::msg(
            "workspace directory is not configured; cannot send local attachment path",
        )
    })?;
    let workspace_canon = std::fs::canonicalize(workspace_dir).with_context(|| {
        format!(
            "workspace_dir {} could not be canonicalized",
            workspace_dir.display()
        )
    })?;
    let target = raw_target.trim();
    let target = target.strip_prefix("file://").unwrap_or(target);
    let target = Path::new(target.strip_prefix("/workspace/").unwrap_or(target));
    let (_, rel_path) = check_workspace_attachment_path(target, workspace_dir, &workspace_canon)
        .with_context(|| {
            format!(
                "attachment path {raw_target} resolves outside workspace {}",
                workspace_canon.display()
            )
        })?;

    if rel_path.as_os_str().is_empty() {
        anyhow::bail!("attachment path is not a regular file: {raw_target}");
    }

    // Open strictly through the capability-scoped Dir handle (`cap-std` rejects
    // symlinks or traversals escaping `root_dir`) using `O_NONBLOCK` on Unix so
    // a pre-existing or concurrently swapped FIFO/special file always returns
    // promptly without blocking a worker thread, then verify `is_file()` and
    // read bounded bytes directly from that exact file handle.
    let root_dir =
        Dir::open_ambient_dir(&workspace_canon, ambient_authority()).with_context(|| {
            format!(
                "workspace_dir {} could not be opened",
                workspace_canon.display()
            )
        })?;
    let mut open_opts = cap_std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = root_dir.open_with(&rel_path, &open_opts).with_context(|| {
        format!("attachment path {raw_target} cannot be opened within workspace")
    })?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to stat attachment handle for {raw_target}"))?;
    if !metadata.is_file() {
        anyhow::bail!("attachment path is not a regular file: {raw_target}");
    }
    if metadata.len() > max_bytes {
        anyhow::bail!(
            "attachment too large ({} bytes, max {}): {raw_target}",
            metadata.len(),
            max_bytes
        );
    }

    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read attachment handle for {raw_target}"))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        anyhow::bail!(
            "attachment grew past limit ({} bytes, max {}): {raw_target}",
            bytes.len(),
            max_bytes
        );
    }

    let file_name = rel_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("file")
        .to_string();

    Ok(OpenedWorkspaceAttachment { file_name, bytes })
}

/// Pull at most `max_bytes` of the response body, returning what was read and
/// whether the body continued past the limit.
///
/// The limit is applied while reading, so a server that keeps streaming cannot
/// grow the buffer past `max_bytes`; callers that want the rest of the body
/// rejected must use [`read_response_body_limited`].
pub(crate) async fn read_response_body_capped(
    mut response: reqwest::Response,
    max_bytes: u64,
) -> anyhow::Result<(Vec<u8>, bool)> {
    let mut body = Vec::new();

    while let Some(chunk) = response.chunk().await? {
        let remaining = max_bytes.saturating_sub(u64::try_from(body.len()).unwrap_or(u64::MAX));
        let room = usize::try_from(remaining).unwrap_or(usize::MAX);
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }

    Ok((body, false))
}

/// Read at most `max_bytes` of the response body, dropping anything past the limit.
pub(crate) async fn read_response_body_truncated(
    response: reqwest::Response,
    max_bytes: u64,
) -> anyhow::Result<Vec<u8>> {
    let (body, _truncated) = read_response_body_capped(response, max_bytes).await?;
    Ok(body)
}

#[cfg(any(feature = "channel-mattermost", feature = "channel-qq"))]
pub(crate) async fn read_response_body_limited(
    response: reqwest::Response,
    mut max_bytes: u64,
) -> anyhow::Result<Vec<u8>> {
    read_response_body_with_budget(response, &mut max_bytes).await
}

/// A declared oversize costs nothing. Once streaming starts, reserve the
/// remaining budget and refund unused bytes only after a complete read.
#[cfg(any(feature = "channel-mattermost", feature = "channel-qq"))]
pub(crate) async fn read_response_body_with_budget(
    response: reqwest::Response,
    budget: &mut u64,
) -> anyhow::Result<Vec<u8>> {
    let max_bytes = *budget;
    if let Some(content_length) = response.content_length()
        && content_length > max_bytes
    {
        anyhow::bail!(
            "response body content length {content_length} exceeds {max_bytes}-byte limit"
        );
    }

    *budget = 0;
    let (body, truncated) = read_response_body_capped(response, max_bytes).await?;
    if truncated {
        anyhow::bail!("response body exceeds {max_bytes}-byte limit");
    }

    *budget = max_bytes - body.len() as u64;
    Ok(body)
}

#[cfg(test)]
pub(crate) async fn spawn_raw_http_response(
    raw_response: Vec<u8>,
    hold_open: bool,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = zeroclaw_spawn::spawn!(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 1024];
        let _ = socket.read(&mut request).await.unwrap();
        socket.write_all(&raw_response).await.unwrap();
        if hold_open {
            std::future::pending::<()>().await;
        }
        socket.shutdown().await.unwrap();
    });

    (format!("http://{address}"), server)
}

pub const BLOCK_KIT_PREFIX: &str = "__ZEROCLAW_BLOCK_KIT__";

/// Strip tool-call envelopes (`<tool_call>`, `<function_calls>` and the other
/// dialects the orchestrator recognises) from text before a channel delivers it.
pub fn strip_tool_call_tags(message: &str) -> String {
    crate::orchestrator::strip_tool_call_tags(message)
}

/// Recognized attachment marker kinds (e.g. `[IMAGE:/path]`, `[DOCUMENT:url]`).
const ATTACHMENT_KINDS: &[&str] = &[
    "IMAGE", "PHOTO", "DOCUMENT", "FILE", "VIDEO", "AUDIO", "VOICE", "LOCATION",
];

/// Parse `[KIND:target]` attachment markers out of a message.
/// Returns cleaned text (markers removed) and a vec of `(kind, target)` pairs.
pub fn parse_attachment_markers(message: &str) -> (String, Vec<(String, String)>) {
    parse_attachment_markers_of_kinds(message, ATTACHMENT_KINDS)
}

pub(crate) fn parse_attachment_markers_of_kinds(
    message: &str,
    kinds: &[&str],
) -> (String, Vec<(String, String)>) {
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
            let kind_upper = kind.trim().to_ascii_uppercase();
            let target = target.trim();
            if target.is_empty() || !kinds.contains(&kind_upper.as_str()) {
                return None;
            }
            Some((kind_upper, target.to_string()))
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

/// Longest caption WhatsApp and Telegram accept on an outbound media message.
/// Both APIs reject a longer caption rather than truncating it, so a message
/// above the limit keeps its text in a separate message instead of losing the
/// media message to a rejection.
#[cfg(any(feature = "channel-telegram", feature = "whatsapp-web"))]
pub(crate) const MAX_MEDIA_CAPTION_CHARS: usize = 1024;

/// The caption `text` can be sent as on a media message, or `None` when it
/// cannot ride as one.
///
/// Surrounding blank lines belong to the message layout rather than to the
/// caption the recipient reads, so the returned caption is trimmed.
///
/// The limit is measured in UTF-16 code units: Telegram counts astral
/// characters (emoji) as two units, so a scalar-value count would let a
/// caption just under the limit be rejected after upload. Markdown formatting
/// is stripped by Telegram's entity parsing, so the raw text is an upper bound
/// on the caption Telegram actually counts.
#[cfg(any(feature = "channel-telegram", feature = "whatsapp-web"))]
pub(crate) fn media_caption(text: &str) -> Option<&str> {
    let caption = text.trim();
    (!caption.is_empty() && caption.encode_utf16().count() <= MAX_MEDIA_CAPTION_CHARS)
        .then_some(caption)
}

/// Minimum reply size, in bytes, that earns a voice note. Byte-measured, so a
/// non-ASCII reply clears the floor with fewer characters than an ASCII one.
#[cfg(any(feature = "channel-telegram", feature = "whatsapp-web", test))]
const MIN_VOICE_REPLY_BYTES: usize = 40;

/// Bytes allowed between the brackets of a leading expressive audio tag. Real
/// tags are short (`[whispers]`, `[strong French accent]`); the bound keeps a
/// long bracketed block from passing as one.
#[cfg(any(feature = "channel-telegram", feature = "whatsapp-web", test))]
const MAX_AUDIO_TAG_INNER_BYTES: usize = 32;

/// Classify a reply that opens with `[`. Returns the skip reason when the
/// bracketed run is machine output, or `None` when it is an expressive audio
/// tag (`[whispers]`, `[very excited]`) decorating real prose.
///
/// Audio tags are stage directions that TTS engines interpret rather than
/// speak, so a reply opening with one is prose and belongs in a voice note.
#[cfg(any(feature = "channel-telegram", feature = "whatsapp-web", test))]
fn leading_bracket_skip_reason(content: &str) -> Option<&'static str> {
    let after_open = content.strip_prefix('[')?;

    // JSON-looking openers: `[{`, `["`, `[0`-`[9`, `[]`.
    if after_open.starts_with(|c: char| matches!(c, '{' | '"' | ']') || c.is_ascii_digit()) {
        return Some("json_array");
    }

    // No closing bracket at all, so nothing identifies this as a tag.
    let Some((inner, tail)) = after_open.split_once(']') else {
        return Some("unclosed_bracket");
    };

    // Attachment markers always carry `:` (`[IMAGE:/path]`), because both
    // parsers key on `split_once(':')`. Audio tags never do, so the colon is
    // what keeps a filesystem path from being read aloud.
    if inner.contains(':') {
        return Some("attachment_marker");
    }
    // Markdown link: `[text](url)`. Without this the URL would be spoken.
    if tail.starts_with('(') {
        return Some("markdown_link");
    }
    // Too long to be a stage direction, so treat it as an unknown bracketed
    // block and keep the pre-existing rejection rather than guessing.
    if inner.len() > MAX_AUDIO_TAG_INNER_BYTES {
        return Some("bracketed_prefix");
    }

    None
}

/// Why a reply was not queued as a TTS voice note, or `None` when it is worth
/// speaking. Voice chats mirror the agent's prose, not its plumbing: URLs,
/// JSON, code blocks, raw tool output and one-line status make poor audio.
#[cfg(any(feature = "channel-telegram", feature = "whatsapp-web", test))]
pub(crate) fn voice_reply_skip_reason(content: &str) -> Option<&'static str> {
    if content.len() <= MIN_VOICE_REPLY_BYTES {
        return Some("too_short");
    }
    if content.starts_with("http") {
        return Some("url_prefix");
    }
    if content.starts_with('{') {
        return Some("json_object");
    }
    if let Some(reason) = leading_bracket_skip_reason(content) {
        return Some(reason);
    }
    if content.starts_with("Error") {
        return Some("error_prefix");
    }
    if content.contains("```") {
        return Some("code_fence");
    }
    if content.contains("tool_call") {
        return Some("tool_call_marker");
    }
    if content.contains("wttr.in") {
        return Some("weather_tool_output");
    }
    None
}

/// A native location pin parsed from a `[LOCATION:...]` marker. Shared by
/// both WhatsApp backends (web protobuf send and Cloud API JSON send).
#[cfg(any(feature = "whatsapp-web", feature = "channel-whatsapp-cloud", test))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WhatsAppLocation {
    pub(crate) lat: f64,
    pub(crate) lng: f64,
    pub(crate) name: Option<String>,
    pub(crate) address: Option<String>,
}

#[cfg(any(feature = "whatsapp-web", feature = "channel-whatsapp-cloud", test))]
impl WhatsAppLocation {
    pub(crate) fn parse(target: &str) -> Option<Self> {
        // Extract the next field.  If the trimmed input starts with `"` the
        // field runs to the closing `"` and may contain commas; otherwise the
        // field ends at the first `,`.  Returns `(field, rest)` — `rest` has
        // already been trimmed and stripped of the separating comma.
        fn next_field(s: &str) -> (&str, &str) {
            let s = s.trim();
            if let Some(inner) = s.strip_prefix('"') {
                if let Some((field, after_quote)) = inner.split_once('"') {
                    // Quoted field: grab everything up to the closing quote.
                    let rest = after_quote.trim();
                    let rest = match rest.strip_prefix(',') {
                        Some(s) => s.trim(),
                        None => "",
                    };
                    return (field, rest);
                }
                // Unclosed quote — treat the rest as one field.
                return (inner, "");
            }
            // Plain field: split on the first comma.
            match s.split_once(',') {
                Some((field, rest)) => (field.trim(), rest.trim()),
                None => (s, ""),
            }
        }

        let (lat_str, rest) = next_field(target);
        let lat: f64 = lat_str.parse().ok()?;
        let (lng_str, rest) = next_field(rest);
        let lng: f64 = lng_str.parse().ok()?;
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
            return None;
        }

        let (name_raw, rest) = next_field(rest);
        let name = (!name_raw.is_empty()).then(|| name_raw.to_string());

        let address = (!rest.is_empty()).then(|| rest.to_string());

        Some(Self {
            lat,
            lng,
            name,
            address,
        })
    }
}

/// Render an inbound static location as chat text, e.g.
/// `[Location: 40.712800, -74.006000 — NYC]`. Shared by both WhatsApp
/// backends so inbound pins read identically regardless of transport.
#[cfg(any(feature = "whatsapp-web", feature = "channel-whatsapp-cloud", test))]
pub(crate) fn format_location_content(lat: f64, lng: f64, name: Option<&str>) -> String {
    match name.filter(|n| !n.is_empty()) {
        Some(name) => format!("[Location: {lat:.6}, {lng:.6} — {name}]"),
        None => format!("[Location: {lat:.6}, {lng:.6}]"),
    }
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-mattermost",
    feature = "channel-zulip",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test
))]
pub(crate) fn new_approval_token() -> String {
    use rand::RngExt;
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..6)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

pub(crate) const APPROVAL_REPLY_YES: &str = "yes";
pub(crate) const APPROVAL_REPLY_YES_SHORT: &str = "y";
pub(crate) const APPROVAL_REPLY_APPROVE: &str = "approve";
pub(crate) const APPROVAL_REPLY_NO: &str = "no";
pub(crate) const APPROVAL_REPLY_NO_SHORT: &str = "n";
pub(crate) const APPROVAL_REPLY_DENY: &str = "deny";
pub(crate) const APPROVAL_REPLY_ALWAYS: &str = "always";

pub fn parse_approval_reply(
    text: &str,
) -> Option<(String, zeroclaw_api::channel::ChannelApprovalResponse)> {
    use zeroclaw_api::channel::ChannelApprovalResponse;
    let lower = text.trim().to_lowercase();
    let mut parts = lower.splitn(2, ' ');
    let token = parts.next()?.to_string();
    if token.len() != 6 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let action_word = parts.next()?.split_whitespace().next()?;
    let response = match action_word {
        APPROVAL_REPLY_YES | APPROVAL_REPLY_YES_SHORT | APPROVAL_REPLY_APPROVE => {
            ChannelApprovalResponse::Approve
        }
        APPROVAL_REPLY_NO | APPROVAL_REPLY_NO_SHORT | APPROVAL_REPLY_DENY => {
            ChannelApprovalResponse::Deny
        }
        APPROVAL_REPLY_ALWAYS => ChannelApprovalResponse::AlwaysApprove,
        _ => return None,
    };
    Some((token, response))
}

/// Ordinary approval prompt used by adapters that refuse strict requests.
#[cfg(any(
    test,
    feature = "channel-discord",
    feature = "channel-mattermost",
    feature = "channel-zulip",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web"
))]
pub(crate) fn build_yesno_approval_prompt(
    token: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
) -> String {
    build_yesno_approval_prompt_with_policy(token, tool_name, arguments_summary, position, false)
}

/// Localized text-reply approval prompt using yes/no/always reply keywords:
/// Discord's plaintext fallback, Signal, WhatsApp, and Slack's polling-mode
/// fallback all send this exact shape. The heading/labels/instruction come
/// from the runtime Fluent catalogue; `token`/`tool_name`/`arguments_summary`
/// are protocol-exact values echoed verbatim — never localized — so a locale
/// switch cannot desync the prompt from [`parse_approval_reply`]. The
/// daemon-owned policy marker is the only input that can suppress the
/// persistent-action `always` reply.
#[cfg(any(
    feature = "channel-discord",
    feature = "channel-mattermost",
    feature = "channel-zulip",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test
))]
pub(crate) fn build_yesno_approval_prompt_with_policy(
    token: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
    strict_session_prompt_approval: bool,
) -> String {
    let position_line = approval_position_line(position);
    let heading = zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-heading-shout");
    let tool_label = zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-tool-label");
    let args_label = zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-args-label");
    let yes_command = format!("{token} {APPROVAL_REPLY_YES}");
    let no_command = format!("{token} {APPROVAL_REPLY_NO}");
    let reply = if strict_session_prompt_approval {
        zeroclaw_runtime::i18n::get_required_cli_string_with_args(
            "channel-approval-reply-instruction-yesno-once",
            &[
                ("yes_command", yes_command.as_str()),
                ("no_command", no_command.as_str()),
            ],
        )
    } else {
        let always_command = format!("{token} {APPROVAL_REPLY_ALWAYS}");
        zeroclaw_runtime::i18n::get_required_cli_string_with_args(
            "channel-approval-reply-instruction-yesno",
            &[
                ("yes_command", yes_command.as_str()),
                ("no_command", no_command.as_str()),
                ("always_command", always_command.as_str()),
            ],
        )
    };
    format!(
        "{heading} [{token}]\n{position_line}{tool_label}: {tool_name}\n{args_label}: {arguments_summary}\n\n{reply}"
    )
}

/// The outbound message for a text approval prompt sent through the
/// channel's own `send`. Inline attachments are off: the prompt quotes the
/// tool's arguments, and a file or media marker in them must be shown to the
/// operator as written, never uploaded or fetched before the call is decided.
#[cfg(any(
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test
))]
pub(crate) fn approval_prompt_message(
    prompt: String,
    recipient: &str,
) -> zeroclaw_api::channel::SendMessage {
    zeroclaw_api::channel::SendMessage::new(prompt, recipient).with_inline_attachments(false)
}

/// Localized `Tool call 2 of 3` line for an approval prompt, already
/// newline-terminated, or empty when there is no counter to show.
///
/// Kept here so every adapter renders the same wording from the same
/// catalogue key and the phrasing cannot drift per channel.
#[cfg(any(
    feature = "channel-discord",
    feature = "channel-mattermost",
    feature = "channel-zulip",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    feature = "channel-matrix",
    feature = "channel-telegram",
    feature = "channel-lark",
    test
))]
pub(crate) fn approval_position_line(position: Option<(u32, u32)>) -> String {
    match position {
        // `1 of 1` tells the operator nothing they did not already know. The
        // rule lives here so no adapter has to remember it.
        Some((_, total)) if total <= 1 => String::new(),
        Some((index, total)) => {
            let text = zeroclaw_runtime::i18n::get_required_cli_string_with_args(
                "channel-approval-position",
                &[
                    ("index", index.to_string().as_str()),
                    ("total", total.to_string().as_str()),
                ],
            );
            format!("{text}\n")
        }
        None => String::new(),
    }
}

/// Localized text-reply approval prompt using approve/deny/always reply
/// keywords: Matrix's own reply parser (distinct from
/// [`parse_approval_reply`]) expects this shape.
#[cfg(any(feature = "channel-matrix", test))]
pub(crate) fn build_approve_deny_approval_prompt(
    token: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
) -> String {
    let header = build_approval_prompt_header(token, tool_name, arguments_summary, position);
    let reply = build_approve_deny_reply_instruction(token);
    format!("{header}\n\n{reply}")
}

#[cfg(any(feature = "channel-matrix", test))]
pub(crate) fn build_approve_deny_approval_prompt_with_policy(
    token: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
    strict_session_prompt_approval: bool,
) -> String {
    let header = build_approval_prompt_header(token, tool_name, arguments_summary, position);
    if !strict_session_prompt_approval {
        return format!(
            "{header}\n\n{}",
            build_approve_deny_reply_instruction(token)
        );
    }
    let approve_command = format!("{token} {APPROVAL_REPLY_APPROVE}");
    let deny_command = format!("{token} {APPROVAL_REPLY_DENY}");
    let reply = zeroclaw_runtime::i18n::get_required_cli_string_with_args(
        "channel-approval-reply-instruction-approve-deny-once",
        &[
            ("approve_command", approve_command.as_str()),
            ("deny_command", deny_command.as_str()),
        ],
    );
    format!("{header}\n\n{reply}")
}

/// The `<TOKEN> approve` / `<TOKEN> deny` / `<TOKEN> always` reply line of an
/// approve/deny approval prompt.
#[cfg(any(feature = "channel-matrix", test))]
pub(crate) fn build_approve_deny_reply_instruction(token: &str) -> String {
    let approve_command = format!("{token} {APPROVAL_REPLY_APPROVE}");
    let deny_command = format!("{token} {APPROVAL_REPLY_DENY}");
    let always_command = format!("{token} {APPROVAL_REPLY_ALWAYS}");
    zeroclaw_runtime::i18n::get_required_cli_string_with_args(
        "channel-approval-reply-instruction-approve-deny",
        &[
            ("approve_command", approve_command.as_str()),
            ("deny_command", deny_command.as_str()),
            ("always_command", always_command.as_str()),
        ],
    )
}

/// Heading, position, tool and arguments lines of a Matrix approval prompt,
/// without the reply instruction.
#[cfg(any(feature = "channel-matrix", test))]
pub(crate) fn build_approval_prompt_header(
    token: &str,
    tool_name: &str,
    arguments_summary: &str,
    position: Option<(u32, u32)>,
) -> String {
    let position_line = approval_position_line(position);
    let heading = zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-heading-shout");
    let tool_label = zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-tool-label");
    let args_label = zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-args-label");
    format!(
        "{heading} [{token}]\n{position_line}{tool_label}: {tool_name}\n{args_label}: {arguments_summary}"
    )
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
pub(crate) struct PendingApproval {
    pub(crate) sender:
        tokio::sync::oneshot::Sender<zeroclaw_api::channel::AttributedApprovalResponse>,
    pub(crate) destination: String,
    pub(crate) tool_name: String,
    /// Actions this card actually presented; `None` means the channel does not
    /// enforce the offered-set check yet. When `Some`, a callback whose action
    /// is absent from the list is rejected as though it was never offered.
    pub(crate) offered_actions: Option<Vec<zeroclaw_api::channel::ChannelApprovalResponse>>,
    pub(crate) strict_session_prompt_approval: bool,
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-matrix",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PendingApprovalResolution {
    NotFound,
    Rejected,
    Resolved,
    ReceiverClosed,
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-matrix",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
impl PendingApprovalResolution {
    #[cfg(any(feature = "channel-matrix", feature = "channel-slack", test))]
    pub(crate) fn suppresses_message(self) -> bool {
        !matches!(self, Self::NotFound)
    }
}

#[cfg(test)]
pub(crate) async fn resolve_pending_approval(
    pending_approvals: &tokio::sync::Mutex<std::collections::HashMap<String, PendingApproval>>,
    token: &str,
    response: zeroclaw_api::channel::ChannelApprovalResponse,
    responder_allowed: bool,
    destination: &str,
) -> PendingApprovalResolution {
    resolve_pending_approval_with_tool(
        pending_approvals,
        token,
        response,
        responder_allowed,
        destination,
    )
    .await
    .0
}

#[cfg(test)]
pub(crate) async fn resolve_pending_approval_with_tool(
    pending_approvals: &tokio::sync::Mutex<std::collections::HashMap<String, PendingApproval>>,
    token: &str,
    response: zeroclaw_api::channel::ChannelApprovalResponse,
    responder_allowed: bool,
    destination: &str,
) -> (PendingApprovalResolution, Option<String>) {
    resolve_pending_approval_attributed_with_tool(
        pending_approvals,
        token,
        zeroclaw_api::channel::AttributedApprovalResponse::operator(response),
        responder_allowed,
        destination,
    )
    .await
}

#[cfg(any(
    feature = "channel-discord",
    feature = "channel-signal",
    feature = "channel-slack",
    feature = "channel-telegram",
    test
))]
pub(crate) async fn resolve_pending_approval_attributed_with_tool(
    pending_approvals: &tokio::sync::Mutex<std::collections::HashMap<String, PendingApproval>>,
    token: &str,
    response: zeroclaw_api::channel::AttributedApprovalResponse,
    responder_allowed: bool,
    destination: &str,
) -> (PendingApprovalResolution, Option<String>) {
    let mut pending_approvals = pending_approvals.lock().await;
    let Some(pending) = pending_approvals.get(token) else {
        return (PendingApprovalResolution::NotFound, None);
    };
    if !responder_allowed || destination.is_empty() || pending.destination != destination {
        return (PendingApprovalResolution::Rejected, None);
    }

    if let Some(offered) = &pending.offered_actions
        && !offered.contains(&response.response)
    {
        return (PendingApprovalResolution::Rejected, None);
    }

    // Required session-prompt approval is single-use. Keep the request parked
    // when an old client or stale button submits `always`; consuming it here
    // would prevent the operator from answering with the valid one-time action.
    if matches!(
        response.response,
        zeroclaw_api::channel::ChannelApprovalResponse::AlwaysApprove
    ) && pending.strict_session_prompt_approval
    {
        return (PendingApprovalResolution::Rejected, None);
    }

    let Some(pending) = pending_approvals.remove(token) else {
        return (PendingApprovalResolution::NotFound, None);
    };
    drop(pending_approvals);
    if pending.sender.send(response).is_ok() {
        (PendingApprovalResolution::Resolved, Some(pending.tool_name))
    } else {
        (PendingApprovalResolution::ReceiverClosed, None)
    }
}

/// Generate a conversation history key from a channel message.
pub fn conversation_history_key(msg: &zeroclaw_api::channel::ChannelMessage) -> String {
    match &msg.thread_ts {
        Some(tid) => format!(
            "{}_{}_{}_{}",
            msg.channel, msg.reply_target, tid, msg.sender
        ),
        None => format!("{}_{}_{}", msg.channel, msg.reply_target, msg.sender),
    }
}

/// Fail with the vendor's status and body when an HTTP response is not a
/// success, otherwise hand the response back so the caller can read it.
///
/// This is the one shape twenty-nine hand-written checks shared: a status
/// test, the status captured, the body read best-effort, and
/// `"<what> failed (<status>): <body>"`. Keeping the message byte-identical
/// means callers migrate without changing what an operator sees in a log.
/// Sites that need something else, such as a typed error, a sanitized body, a
/// status-specific retry, or a body that must stay unread so it can be
/// streamed — keep their own check on purpose.
#[cfg(any(
    feature = "channel-dingtalk",
    feature = "channel-discord",
    feature = "channel-line",
    feature = "channel-mochat",
    feature = "channel-qq",
    feature = "channel-twitter",
    feature = "channel-wechat",
    feature = "channel-wecom"
))]
pub(crate) async fn ensure_success(
    resp: reqwest::Response,
    what: &str,
) -> anyhow::Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let err = resp.text().await.unwrap_or_default();
    anyhow::bail!("{what} failed ({status}): {err}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_override_text_prompts_offer_always() {
        let tool = zeroclaw_api::channel::COST_LIMIT_OVERRIDE_APPROVAL;
        let yesno = super::build_yesno_approval_prompt("ab12cd", tool, "limit reached", None);
        let approve_deny =
            super::build_approve_deny_approval_prompt("ab12cd", tool, "limit reached", None);
        assert!(yesno.contains("ab12cd always"));
        assert!(approve_deny.contains("ab12cd always"));
        assert!(yesno.contains("ab12cd yes") && yesno.contains("ab12cd no"));
        assert!(approve_deny.contains("ab12cd approve") && approve_deny.contains("ab12cd deny"));
    }

    #[tokio::test]
    async fn cost_override_accepts_always_and_consumes_the_prompt() {
        use super::{PendingApproval, PendingApprovalResolution};
        use zeroclaw_api::channel::ChannelApprovalResponse;
        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "ab12cd".to_string(),
            PendingApproval {
                sender: tx,
                destination: "chat".to_string(),
                tool_name: zeroclaw_api::channel::COST_LIMIT_OVERRIDE_APPROVAL.to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );
        assert_eq!(
            super::resolve_pending_approval(
                &pending,
                "ab12cd",
                ChannelApprovalResponse::AlwaysApprove,
                true,
                "chat"
            )
            .await,
            PendingApprovalResolution::Resolved
        );
        assert!(pending.lock().await.is_empty());
        assert_eq!(
            rx.await.unwrap().response,
            ChannelApprovalResponse::AlwaysApprove
        );
    }

    #[cfg(feature = "channel-qq")]
    #[tokio::test]
    async fn ensure_success_passes_a_success_through_and_reports_status_and_body_otherwise() {
        let (url, server) = spawn_raw_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            false,
        )
        .await;
        let resp = reqwest::get(&url).await.unwrap();
        let resp = ensure_success(resp, "QQ sendMessage").await.unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
        server.await.unwrap();

        let (url, server) = spawn_raw_http_response(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\nboom!".to_vec(),
            false,
        )
        .await;
        let resp = reqwest::get(&url).await.unwrap();
        let err = ensure_success(resp, "QQ sendMessage").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "QQ sendMessage failed (500 Internal Server Error): boom!"
        );
        server.await.unwrap();
    }

    /// Verifies the exported compatibility wrapper retains the legacy UTF-8 boundary contract.
    #[expect(
        deprecated,
        reason = "tests the deprecated floor_char_boundary wrapper the crate still exports"
    )]
    #[test]
    fn floor_char_boundary_compatibility_wrapper_delegates_to_std() {
        let text = "abc😀def";

        assert_eq!(floor_char_boundary(text, 5), 3);
        assert_eq!(floor_char_boundary(text, usize::MAX), text.len());
    }

    async fn response_from_raw_http(
        raw_response: Vec<u8>,
        hold_open: bool,
    ) -> (reqwest::Response, tokio::task::JoinHandle<()>) {
        let (url, server) = spawn_raw_http_response(raw_response, hold_open).await;
        let response = reqwest::get(url).await.unwrap();
        (response, server)
    }

    #[cfg(any(feature = "channel-mattermost", feature = "channel-qq"))]
    #[tokio::test]
    async fn bounded_response_body_rejects_declared_oversize() {
        let (response, server) = response_from_raw_http(
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n".to_vec(),
            true,
        )
        .await;

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_response_body_limited(response, 5),
        )
        .await
        .expect("declared oversize must be rejected before reading the body")
        .unwrap_err();
        server.abort();

        assert!(
            error
                .to_string()
                .contains("content length 6 exceeds 5-byte limit")
        );
    }

    #[cfg(any(feature = "channel-mattermost", feature = "channel-qq"))]
    #[tokio::test]
    async fn bounded_response_body_accepts_chunked_body_at_limit() {
        let (response, server) = response_from_raw_http(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n3\r\ncde\r\n0\r\n\r\n".to_vec(),
            false,
        )
        .await;

        let body = read_response_body_limited(response, 5).await.unwrap();
        server.await.unwrap();

        assert_eq!(body, b"abcde");
    }

    #[tokio::test]
    async fn truncated_response_body_stops_at_the_limit_of_an_unterminated_body() {
        let (response, server) = response_from_raw_http(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n".to_vec(),
            true,
        )
        .await;

        let body = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_response_body_truncated(response, 5),
        )
        .await
        .expect("a body without an end must be cut at the limit")
        .unwrap();
        server.abort();

        assert_eq!(body, b"abcde");
    }

    #[tokio::test]
    async fn capped_response_body_reports_a_truncated_body() {
        let (response, server) = response_from_raw_http(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n".to_vec(),
            true,
        )
        .await;

        let (body, truncated) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_response_body_capped(response, 5),
        )
        .await
        .expect("a body without an end must be cut at the limit")
        .unwrap();
        server.abort();

        assert_eq!(body, b"abcde");
        assert!(truncated);
    }

    #[cfg(any(feature = "channel-mattermost", feature = "channel-qq"))]
    #[tokio::test]
    async fn bounded_response_body_rejects_chunked_body_over_limit() {
        let (response, server) = response_from_raw_http(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n".to_vec(),
            true,
        )
        .await;

        let mut budget = 5;
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_response_body_with_budget(response, &mut budget),
        )
        .await
        .expect("chunked oversize must be rejected before the response ends")
        .unwrap_err();
        server.abort();

        assert!(error.to_string().contains("exceeds 5-byte limit"));
        assert_eq!(budget, 0, "a second file cannot reuse the streamed bytes");
    }

    #[cfg(any(feature = "channel-slack", feature = "channel-telegram"))]
    #[test]
    fn lifecycle_progress_maps_typed_events_to_fluent_keys() {
        assert_eq!(
            [
                ProgressEvent::Received,
                ProgressEvent::Planning,
                ProgressEvent::WaitingOnModel,
                ProgressEvent::RunningTool,
                ProgressEvent::CompactingContext,
                ProgressEvent::FinalizingResponse,
            ]
            .map(lifecycle_progress_fluent_key),
            [
                "channel-runtime-progress-received",
                "channel-runtime-progress-planning",
                "channel-runtime-progress-waiting-on-model",
                "channel-runtime-progress-running-tool",
                "channel-runtime-progress-compacting-context",
                "channel-runtime-progress-finalizing-response",
            ]
        );
    }

    #[test]
    fn strip_drops_truncated_function_calls_envelope_keeps_prose() {
        // Truncated `<function_calls><invoke …><parameter …` (model cut off):
        // the broken tail is dropped, the preceding prose survives.
        let msg = "Here's the result:\n<function_calls>\n<invoke name=\"shell\">\n<parameter name=\"command\">sed -n '1,5p' file.rs";
        assert_eq!(strip_tool_call_tags(msg), "Here's the result:");

        // Envelope-only (no prose) -> empty.
        let only = "<function_calls>\n<invoke name=\"shell\">\n<parameter name=\"command\">date";
        assert_eq!(strip_tool_call_tags(only), "");

        // Complete envelope is still stripped (unchanged behaviour).
        let complete = "before <function_calls><invoke name=\"shell\"><parameter name=\"command\">date</parameter></invoke></function_calls> after";
        assert_eq!(strip_tool_call_tags(complete), "before  after");
    }

    #[test]
    fn strip_keeps_prose_that_merely_mentions_a_tag() {
        // An unterminated opener followed by ordinary prose (not tool structure)
        // is kept — the model is talking about the tag, not calling a tool.
        let msg =
            "The bug is that models emit <function_calls> and never close it, hanging the parser.";
        assert_eq!(strip_tool_call_tags(msg), msg);
    }

    #[test]
    fn strip_keeps_unterminated_example_followed_by_prose() {
        // An unterminated opener IS followed by tool structure, but prose
        // resumes after it — so it's an inline example, not a truncation.
        // Keep it verbatim (the EOF rule: a real truncation ends the message).
        let xml_example = "The model emits <function_calls><invoke name=\"x\"> and then keeps going. This sentence matters.";
        assert_eq!(strip_tool_call_tags(xml_example), xml_example);

        let json_example = "Emit <tool_call> {then describe the schema} in your docs.";
        assert_eq!(strip_tool_call_tags(json_example), json_example);
    }

    #[test]
    fn strip_still_drops_genuine_truncation_to_end() {
        // No prose after the structure — the model was cut off mid-call. Drop.
        let truncated = "Here's the result:\n<function_calls>\n<invoke name=\"shell\">\n<parameter name=\"command\">sed -n '1,5p' file.rs";
        assert_eq!(strip_tool_call_tags(truncated), "Here's the result:");

        // Cut off mid-tag (no closing '>') is also a truncation.
        let mid_tag = "Working on it <function_calls><invoke name=\"sh";
        assert_eq!(strip_tool_call_tags(mid_tag), "Working on it");
    }

    #[test]
    fn strip_removes_every_tool_call_dialect() {
        for name in [
            "function_calls",
            "function_call",
            "tool_call",
            "tool-call",
            "toolcall",
            "invoke",
            "tool",
        ] {
            let closed = format!("A <{name}>{{\"name\":\"shell\"}}</{name}> B");
            assert_eq!(strip_tool_call_tags(&closed), "A  B", "{name}");
            let unclosed = format!("A <{name}>{{\"name\":\"shell\"}}");
            assert_eq!(strip_tool_call_tags(&unclosed), "A", "{name}");
        }
    }

    #[test]
    fn parse_attachment_markers_extracts_known_kinds() {
        let (cleaned, attachments) =
            parse_attachment_markers("Here [IMAGE:/tmp/a.png] and [DOCUMENT:/tmp/b.pdf] done");
        assert_eq!(cleaned, "Here  and  done");
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0], ("IMAGE".into(), "/tmp/a.png".into()));
        assert_eq!(attachments[1], ("DOCUMENT".into(), "/tmp/b.pdf".into()));
    }

    #[test]
    fn parse_attachment_markers_preserves_unknown_kinds() {
        let (cleaned, attachments) = parse_attachment_markers("Check [UNKNOWN:foo] out");
        assert_eq!(cleaned, "Check [UNKNOWN:foo] out");
        assert!(attachments.is_empty());
    }

    #[test]
    fn parse_attachment_markers_delivers_echoed_media_placeholder_as_prose() {
        // A text-only model sees the degradation placeholder in its history
        // and may repeat it; the reply must reach the user as readable text,
        // not as a marker or a stray bracket span.
        let reply = format!(
            "I can't view that, it shows as {}.",
            zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER
        );
        let (cleaned, attachments) = parse_attachment_markers(&reply);
        assert_eq!(cleaned, reply);
        assert!(attachments.is_empty());
        assert!(!cleaned.contains('['));
    }

    #[test]
    fn parse_attachment_markers_preserves_empty_target() {
        let (cleaned, attachments) = parse_attachment_markers("See [IMAGE:] here");
        assert_eq!(cleaned, "See [IMAGE:] here");
        assert!(attachments.is_empty());
    }

    #[test]
    fn parse_attachment_markers_no_markers() {
        let (cleaned, attachments) = parse_attachment_markers("Hello world");
        assert_eq!(cleaned, "Hello world");
        assert!(attachments.is_empty());
    }

    #[test]
    fn parse_attachment_markers_all_kinds() {
        let input = "[IMAGE:a] [PHOTO:b] [DOCUMENT:c] [FILE:d] [VIDEO:e] [AUDIO:f] [VOICE:g]";
        let (_, attachments) = parse_attachment_markers(input);
        assert_eq!(attachments.len(), 7);
    }

    #[test]
    fn parse_attachment_markers_case_insensitive_kind() {
        let (_, attachments) = parse_attachment_markers("[image:/tmp/a.png]");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].0, "IMAGE");
    }

    #[test]
    fn parse_attachment_markers_of_kinds_leaves_other_kinds_in_text() {
        let (cleaned, attachments) = parse_attachment_markers_of_kinds(
            "Pin [LOCATION:40.7,-74.0] pic [IMAGE:/tmp/a.png]",
            &["LOCATION"],
        );
        assert_eq!(cleaned, "Pin  pic [IMAGE:/tmp/a.png]");
        assert_eq!(
            attachments,
            vec![("LOCATION".to_string(), "40.7,-74.0".to_string())]
        );
    }

    /// A reply opening with an ElevenLabs v3 expressive audio tag is prose
    /// written for speech, so it must reach TTS rather than be filtered out
    /// as machine output.
    #[test]
    fn voice_reply_accepts_leading_audio_tags() {
        for content in [
            "[dramatic] Signori, si alza il sipario sulla serata.",
            "[exhales] Ascoltate, ascoltate... e l'aria della sera.",
            "[very excited] Ho finito di preparare il tuo riepilogo!",
            "[pause 2s] Adesso arriva la parte piu interessante del racconto.",
            "[strong French accent] Bonjour, comment allez-vous aujourd'hui?",
            "[whispers][slowly] Ascoltate bene quello che sto per dire.",
        ] {
            assert_eq!(voice_reply_skip_reason(content), None, "input: {content}");
        }
    }

    /// The control case from the report: prose with no leading bracket was
    /// always voiced and must stay that way.
    #[test]
    fn voice_reply_accepts_plain_prose() {
        assert_eq!(
            voice_reply_skip_reason("Si apra il sipario, si accordi l'orchestra!"),
            None
        );
    }

    #[test]
    fn voice_reply_keeps_markdown_prose_eligible() {
        assert_eq!(
            voice_reply_skip_reason(
                "**Summary:** the deployment completed successfully and is ready for review."
            ),
            None
        );
    }

    /// The bracket clause still has to reject genuine machine output. An
    /// attachment marker reaching TTS would read a filesystem path aloud.
    #[test]
    fn voice_reply_rejects_bracketed_machine_output() {
        for (content, expected) in [
            (
                "[{\"a\":1},{\"b\":2}] ecco il meteo di oggi per Roma.",
                "json_array",
            ),
            (
                "[\"alpha\",\"beta\",\"gamma\",\"delta\",\"epsilon\"]",
                "json_array",
            ),
            (
                "[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]",
                "json_array",
            ),
            (
                "[] plus filler text to clear the length floor here",
                "json_array",
            ),
            (
                "[IMAGE:/home/pi/chart.png] Ecco il grafico richiesto.",
                "attachment_marker",
            ),
            (
                "[VOICE:/tmp/zeroclaw/out.ogg] Nota vocale registrata.",
                "attachment_marker",
            ),
            (
                "[DOCUMENT:https://example.com/report.pdf] Ecco il file.",
                "attachment_marker",
            ),
            (
                "[Guida](https://example.com/docs) ecco il link utile.",
                "markdown_link",
            ),
            (
                "[unclosed tag and a sentence that never closes it",
                "unclosed_bracket",
            ),
            (
                "[didascalia molto lunga che sfora il limite dei tag] ok",
                "bracketed_prefix",
            ),
        ] {
            assert_eq!(
                voice_reply_skip_reason(content),
                Some(expected),
                "input: {content}"
            );
        }
    }

    /// The clauses that predate the audio-tag fix keep their behavior.
    #[test]
    fn voice_reply_rejects_non_bracket_machine_output() {
        for (content, expected) in [
            (
                "{\"ok\":true,\"result\":{\"message_id\":123456}}",
                "json_object",
            ),
            (
                "https://example.com/a/very/long/path/that/clears",
                "url_prefix",
            ),
            (
                "Error: the provider refused the request again.",
                "error_prefix",
            ),
            (
                "Ecco:\n```bash\nls -la\n``` e poi fammi sapere tutto.",
                "code_fence",
            ),
            (
                "Ho ricevuto un tool_call malformato, riprovo.",
                "tool_call_marker",
            ),
            (
                "Meteo da wttr.in: Roma 21 gradi, cielo sereno.",
                "weather_tool_output",
            ),
        ] {
            assert_eq!(
                voice_reply_skip_reason(content),
                Some(expected),
                "input: {content}"
            );
        }
    }

    /// The length floor is measured on the full reply, tag included, so a
    /// leading tag can never shorten a reply into rejection.
    #[test]
    fn voice_reply_length_floor_is_measured_on_the_full_reply() {
        assert_eq!(voice_reply_skip_reason(&"x".repeat(41)), None);
        assert_eq!(voice_reply_skip_reason(&"x".repeat(40)), Some("too_short"));
        assert_eq!(
            voice_reply_skip_reason(&format!("[whispers]{}", "x".repeat(31))),
            None
        );
        assert_eq!(voice_reply_skip_reason("[laughs]"), Some("too_short"));
        assert_eq!(
            voice_reply_skip_reason("[dramatic] Ciao!"),
            Some("too_short")
        );
    }

    /// Pins the classifier so a refactor that breaks tag recognition or the
    /// marker guard fails loudly rather than silently.
    #[test]
    fn leading_bracket_classifier_distinguishes_tags_from_markers() {
        assert_eq!(leading_bracket_skip_reason("[whispers] rest"), None);
        assert_eq!(
            leading_bracket_skip_reason("[IMAGE:/x] rest"),
            Some("attachment_marker")
        );
        assert_eq!(leading_bracket_skip_reason("no bracket here"), None);
    }

    #[test]
    fn location_marker_parses_coordinates_name_and_address() {
        // Bare coordinates.
        assert_eq!(
            WhatsAppLocation::parse("40.7128,-74.0060"),
            Some(WhatsAppLocation {
                lat: 40.7128,
                lng: -74.0060,
                name: None,
                address: None,
            })
        );
        // Coordinates + name, with surrounding whitespace trimmed.
        assert_eq!(
            WhatsAppLocation::parse(" 40.7128 , -74.0060 , Statue of Liberty "),
            Some(WhatsAppLocation {
                lat: 40.7128,
                lng: -74.0060,
                name: Some("Statue of Liberty".to_string()),
                address: None,
            })
        );
        // The address is the trailing field and may contain commas.
        assert_eq!(
            WhatsAppLocation::parse("40.7128,-74.0060,Liberty Island,New York, NY 10004"),
            Some(WhatsAppLocation {
                lat: 40.7128,
                lng: -74.0060,
                name: Some("Liberty Island".to_string()),
                address: Some("New York, NY 10004".to_string()),
            })
        );
        // Double-quoted name may contain commas.
        assert_eq!(
            WhatsAppLocation::parse("40.7128,-74.0060,\"ACME, Inc.\",New York, NY 10004"),
            Some(WhatsAppLocation {
                lat: 40.7128,
                lng: -74.0060,
                name: Some("ACME, Inc.".to_string()),
                address: Some("New York, NY 10004".to_string()),
            })
        );
        // Quoted name without trailing address.
        assert_eq!(
            WhatsAppLocation::parse("40.7128,-74.0060,\"ACME, Inc.\""),
            Some(WhatsAppLocation {
                lat: 40.7128,
                lng: -74.0060,
                name: Some("ACME, Inc.".to_string()),
                address: None,
            })
        );
    }

    #[test]
    fn location_marker_rejects_out_of_range_coordinates() {
        assert_eq!(WhatsAppLocation::parse("91.0,0.0"), None);
        assert_eq!(WhatsAppLocation::parse("-91.0,0.0"), None);
        assert_eq!(WhatsAppLocation::parse("0.0,181.0"), None);
        assert_eq!(WhatsAppLocation::parse("0.0,-181.0"), None);
    }

    #[test]
    fn location_marker_rejects_malformed_input() {
        assert_eq!(WhatsAppLocation::parse("not-a-number,0.0"), None);
        assert_eq!(WhatsAppLocation::parse("40.7128"), None);
        assert_eq!(WhatsAppLocation::parse(""), None);
    }

    #[test]
    fn format_location_content_omits_empty_name() {
        assert_eq!(
            format_location_content(40.7128, -74.0060, Some("NYC")),
            "[Location: 40.712800, -74.006000 — NYC]"
        );
        assert_eq!(
            format_location_content(40.7128, -74.0060, Some("")),
            "[Location: 40.712800, -74.006000]"
        );
        assert_eq!(
            format_location_content(40.7128, -74.0060, None),
            "[Location: 40.712800, -74.006000]"
        );
    }

    // Multi-byte text around every split point of the helpers below, pinned
    // against the byte-indexed implementations they replaced.

    #[test]
    fn truncate_with_ellipsis_counts_characters_in_multibyte_text() {
        assert_eq!(truncate_with_ellipsis("日本語テキスト", 3), "日本語...");
        assert_eq!(truncate_with_ellipsis("日本語", 3), "日本語");
        assert_eq!(truncate_with_ellipsis("ab 日本", 3), "ab...");
        assert_eq!(truncate_with_ellipsis("🌍🌍🌍", 2), "🌍🌍...");
        assert_eq!(truncate_with_ellipsis("日", 0), "...");
        assert_eq!(truncate_with_ellipsis("", 0), "");
    }

    #[test]
    fn parse_attachment_markers_handles_multibyte_text_around_markers() {
        assert_eq!(
            parse_attachment_markers("前[IMAGE:/tmp/写真.png]後[注意]終"),
            (
                "前後[注意]終".to_string(),
                vec![("IMAGE".to_string(), "/tmp/写真.png".to_string())]
            )
        );
        assert_eq!(
            parse_attachment_markers("前[IMAGE:写真"),
            ("前[IMAGE:写真".to_string(), Vec::new())
        );
        assert_eq!(
            parse_attachment_markers("[[IMAGE:写]真]"),
            ("[[IMAGE:写]真]".to_string(), Vec::new())
        );
    }

    #[test]
    fn leading_bracket_classifier_handles_multibyte_tags() {
        assert_eq!(leading_bracket_skip_reason("[ささやき]こんにちは"), None);
        assert_eq!(
            leading_bracket_skip_reason("[長い長い長い長い長い長]本文"),
            Some("bracketed_prefix")
        );
        assert_eq!(
            leading_bracket_skip_reason("[画像:/tmp/写真]"),
            Some("attachment_marker")
        );
        assert_eq!(
            leading_bracket_skip_reason("[リンク](https://example.com)"),
            Some("markdown_link")
        );
        assert_eq!(
            leading_bracket_skip_reason("[未完"),
            Some("unclosed_bracket")
        );
    }

    #[test]
    fn location_marker_parses_multibyte_name_and_address() {
        assert_eq!(
            WhatsAppLocation::parse("35.6, 139.7, \"東京, タワー\", 住所 日本"),
            Some(WhatsAppLocation {
                lat: 35.6,
                lng: 139.7,
                name: Some("東京, タワー".to_string()),
                address: Some("住所 日本".to_string()),
            })
        );
        assert_eq!(
            WhatsAppLocation::parse("1,2,名前,住所, 二"),
            Some(WhatsAppLocation {
                lat: 1.0,
                lng: 2.0,
                name: Some("名前".to_string()),
                address: Some("住所, 二".to_string()),
            })
        );
        assert_eq!(
            WhatsAppLocation::parse("1,2,\"未完の名前"),
            Some(WhatsAppLocation {
                lat: 1.0,
                lng: 2.0,
                name: Some("未完の名前".to_string()),
                address: None,
            })
        );
    }

    #[test]
    fn new_approval_token_is_6_char_alphanumeric() {
        let token = super::new_approval_token();
        assert_eq!(token.len(), 6);
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[tokio::test]
    async fn pending_approval_guard_removes_entry_after_cancellation() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        pending.lock().await.insert("cancelled".to_string(), ());
        let (armed_tx, armed_rx) = tokio::sync::oneshot::channel();
        let task_pending = Arc::clone(&pending);
        let task = zeroclaw_spawn::spawn!(async move {
            let _guard = PendingApprovalGuard::new(task_pending, "cancelled".to_string());
            let _ = armed_tx.send(());
            std::future::pending::<()>().await;
        });
        armed_rx.await.unwrap();
        task.abort();
        let _ = task.await;

        assert!(!pending.lock().await.contains_key("cancelled"));
    }

    #[tokio::test]
    async fn pending_approval_guard_remove_takes_entry_and_disarms_drop() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        pending.lock().await.insert("removed".to_string(), ());
        let mut guard = PendingApprovalGuard::new(Arc::clone(&pending), "removed".to_string());

        guard.remove().await;
        assert!(!pending.lock().await.contains_key("removed"));

        // A still-armed guard would remove this re-registered entry on drop.
        pending.lock().await.insert("removed".to_string(), ());
        drop(guard);

        assert!(pending.lock().await.contains_key("removed"));
    }

    #[tokio::test]
    async fn pending_approval_guard_disarm_leaves_entry_on_drop() {
        let pending = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        pending.lock().await.insert("claimed".to_string(), ());
        let mut guard = PendingApprovalGuard::new(Arc::clone(&pending), "claimed".to_string());

        guard.disarm();
        drop(guard);

        assert!(pending.lock().await.contains_key("claimed"));
    }

    #[test]
    fn parse_approval_reply_accepts_canonical_forms() {
        use zeroclaw_api::channel::ChannelApprovalResponse;
        let cases = [
            ("abc123 yes", ChannelApprovalResponse::Approve),
            ("abc123 y", ChannelApprovalResponse::Approve),
            ("abc123 approve", ChannelApprovalResponse::Approve),
            ("ABC123 YES", ChannelApprovalResponse::Approve),
            (
                "abc123 yes please go ahead",
                ChannelApprovalResponse::Approve,
            ),
            ("abc123 no", ChannelApprovalResponse::Deny),
            ("abc123 n", ChannelApprovalResponse::Deny),
            ("abc123 deny", ChannelApprovalResponse::Deny),
            ("abc123 always", ChannelApprovalResponse::AlwaysApprove),
        ];
        for (input, expected) in cases {
            let (token, response) = super::parse_approval_reply(input)
                .unwrap_or_else(|| panic!("expected Some for input {:?}", input));
            assert_eq!(
                token,
                input.trim().to_lowercase().split(' ').next().unwrap()
            );
            assert_eq!(response, expected, "input: {input:?}");
        }
    }

    #[test]
    fn parse_approval_reply_rejects_bad_input() {
        let bad = [
            "yes",
            "abc123",
            "abc 123 yes",
            "toolname yes",
            "abc123 maybe",
            "",
            "abc123 ",
        ];
        for input in bad {
            assert!(
                super::parse_approval_reply(input).is_none(),
                "expected None for input {:?}",
                input
            );
        }
    }

    #[test]
    fn yesno_approval_prompt_keywords_still_parse_via_parse_approval_reply() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        // Localization must not desync the prompt text from
        // `parse_approval_reply`: whatever locale is active, the reply
        // keywords embedded in the prompt prose must remain the literal
        // ASCII words the parser expects. Exercises the exact prompt shared
        // by Discord's plaintext fallback, Signal, WhatsApp, and Slack's
        // polling-mode fallback.
        let token = "ab12cd";
        let prompt = super::build_yesno_approval_prompt(token, "shell", "ls -la", None);
        assert!(
            prompt.contains(token),
            "prompt should echo the token verbatim; got {prompt:?}"
        );
        assert!(
            prompt.contains("shell") && prompt.contains("ls -la"),
            "prompt should echo the tool name and args verbatim; got {prompt:?}"
        );

        for (word, expected) in [
            ("yes", ChannelApprovalResponse::Approve),
            ("no", ChannelApprovalResponse::Deny),
            ("always", ChannelApprovalResponse::AlwaysApprove),
        ] {
            let reply = format!("{token} {word}");
            assert!(
                prompt.contains(&reply),
                "prompt should show the exact reply {reply:?}; got {prompt:?}"
            );
            let (parsed_token, response) = super::parse_approval_reply(&reply)
                .unwrap_or_else(|| panic!("{reply:?} should parse"));
            assert_eq!(parsed_token, token);
            assert_eq!(response, expected);
        }
    }

    #[test]
    fn session_prompt_text_approval_prompt_hides_persistent_action() {
        let prompt = super::build_yesno_approval_prompt_with_policy(
            "ab12cd",
            "session_prompt_set",
            "action: set",
            None,
            true,
        );
        assert!(prompt.contains("ab12cd yes"));
        assert!(prompt.contains("ab12cd no"));
        assert!(
            !prompt.contains("ab12cd always"),
            "strict session-prompt approval must not advertise always: {prompt:?}"
        );

        let ordinary =
            super::build_yesno_approval_prompt_with_policy("ab12cd", "shell", "ls", None, false);
        assert!(ordinary.contains("ab12cd always"));

        let explicit_strict =
            super::build_yesno_approval_prompt_with_policy("ab12cd", "shell", "ls", None, true);
        assert!(
            !explicit_strict.contains("ab12cd always"),
            "the explicit policy marker must be the only strictness input: {explicit_strict:?}"
        );
    }

    #[test]
    fn approval_prompt_shows_batch_position_when_batch_has_several_calls() {
        // Back-to-back cards from one message are indistinguishable before the
        // operator taps, so a multi-call batch must say which call it is.
        let prompt = super::build_yesno_approval_prompt("ab12cd", "shell", "ls -la", Some((2, 3)));
        assert!(
            prompt.contains('2') && prompt.contains('3'),
            "prompt should carry the batch counter; got {prompt:?}"
        );
        // The counter belongs above the tool line so it is read first.
        let counter_at = prompt
            .find('2')
            .expect("counter should be present in the prompt");
        let tool_at = prompt
            .find("shell")
            .expect("tool name should be present in the prompt");
        assert!(
            counter_at < tool_at,
            "counter should precede the tool line; got {prompt:?}"
        );
    }

    #[test]
    fn approval_prompt_message_turns_inline_attachments_off() {
        let prompt =
            super::build_yesno_approval_prompt("ab12cd", "send_via", "body: [FILE:/ws/a]", None);
        let message = super::approval_prompt_message(prompt.clone(), "C123");
        assert_eq!(message.content, prompt);
        assert_eq!(message.recipient, "C123");
        assert!(
            !message.inline_attachments,
            "an approval prompt must not upload files named in its arguments"
        );
    }

    #[test]
    fn approval_prompt_omits_position_for_a_single_call_batch() {
        // `1 of 1` tells the operator nothing, and every adapter would
        // otherwise have to special-case it.
        let with_single = super::build_yesno_approval_prompt("ab12cd", "shell", "x", Some((1, 1)));
        let without = super::build_yesno_approval_prompt("ab12cd", "shell", "x", None);
        assert_eq!(
            with_single, without,
            "a one-call batch should render exactly as an unpositioned prompt"
        );
    }

    #[test]
    fn position_counter_reports_raw_batch_position_not_approval_count() {
        use zeroclaw_api::channel::{ApprovalPosition, ChannelApprovalRequest};

        // The batch is three calls and only the second needs approval. The
        // card must read "2 of 3" — the model-issued position — rather than
        // "1 of 1", which would be the approval-required count. Computing the
        // latter would require the approval set before the first card renders.
        let request = ChannelApprovalRequest {
            tool_name: "stake_tx_build".to_string(),
            arguments_summary: "action: deactivate".to_string(),
            raw_arguments: None,
            position: Some(ApprovalPosition { index: 2, total: 3 }),
            thread_ts: None,
            strict_session_prompt_approval: false,
        };

        assert_eq!(request.position_counter(), Some((2, 3)));
    }

    #[test]
    fn position_counter_is_absent_without_a_position() {
        use zeroclaw_api::channel::ChannelApprovalRequest;

        let request = ChannelApprovalRequest {
            tool_name: "shell".to_string(),
            arguments_summary: "ls -la".to_string(),
            raw_arguments: None,
            position: None,
            thread_ts: None,
            strict_session_prompt_approval: false,
        };

        assert_eq!(request.position_counter(), None);
    }

    #[test]
    fn approve_deny_approval_prompt_matches_matrix_own_parser_keywords() {
        // Same desync guard as above, for Matrix's `approve`/`deny`/`always`
        // reply shape (Matrix uses its own parser, not
        // `parse_approval_reply`, but the keyword contract is identical).
        let token = "AB12CD34";
        let prompt = super::build_approve_deny_approval_prompt(token, "shell", "ls -la", None);
        assert!(prompt.contains(token));
        for word in ["approve", "deny", "always"] {
            let reply = format!("{token} {word}");
            assert!(
                prompt.contains(&reply),
                "prompt should show the exact reply {reply:?}; got {prompt:?}"
            );
        }
    }

    #[test]
    fn session_prompt_matrix_approval_prompt_hides_persistent_action() {
        let prompt = super::build_approve_deny_approval_prompt_with_policy(
            "AB12CD34",
            "session_prompt_delete",
            "action: delete",
            None,
            true,
        );
        assert!(prompt.contains("AB12CD34 approve"));
        assert!(prompt.contains("AB12CD34 deny"));
        assert!(!prompt.contains("AB12CD34 always"));

        let explicit_strict = super::build_approve_deny_approval_prompt_with_policy(
            "AB12CD34", "shell", "ls", None, true,
        );
        assert!(!explicit_strict.contains("AB12CD34 always"));
    }

    #[test]
    fn literal_approval_keys_in_listed_adapter_sources_resolve() {
        // Heuristic smoke guard for literal Fluent keys in the current
        // adapter list. It complements, but does not replace, compile-time
        // feature coverage or the explicit catalogue-key tests.
        // `include_str!` embeds each source at compile time regardless of its
        // `#[cfg(feature = ...)]`, so this always-compiled test can catch
        // literal-key typos in feature-gated sources.
        const SOURCES: &[&str] = &[
            include_str!("telegram.rs"),
            include_str!("discord/mod.rs"),
            include_str!("discord/approval.rs"),
            include_str!("slack.rs"),
            include_str!("matrix.rs"),
            include_str!("signal.rs"),
            include_str!("whatsapp.rs"),
            include_str!("whatsapp_web.rs"),
            include_str!("acp_channel.rs"),
            include_str!("util.rs"),
        ];
        let mut keys = std::collections::BTreeSet::new();
        for src in SOURCES {
            // Capture the quoted first argument of every runtime lookup call
            // (`get_required_cli_string` also prefixes the `_with_args`
            // form), keeping only approval keys.
            for (idx, _) in src.match_indices("get_required_cli_string") {
                let rest = &src[idx..];
                let Some(open) = rest.find('"') else {
                    continue;
                };
                let after = &rest[open + 1..];
                let Some(close) = after.find('"') else {
                    continue;
                };
                let key = &after[..close];
                if key.starts_with("channel-") && key.contains("approval") {
                    keys.insert(key.to_string());
                }
            }
        }
        assert!(
            keys.len() >= 18,
            "expected to scan the shared approval keys across adapters; found only {} ({keys:?}) — the scanner is likely broken",
            keys.len()
        );
        for key in &keys {
            // Supply dummy values for every arg any approval key might take.
            // Fluent ignores args a message doesn't reference, so no-arg keys
            // still resolve; arg-requiring messages resolved with no args
            // would otherwise fail to format and false-positive here.
            let resolved = zeroclaw_runtime::i18n::get_required_cli_string_with_args(
                key,
                &[
                    ("tool", "TOOL"),
                    ("target", "TARGET"),
                    ("caller", "CALLER"),
                    ("yes_command", "TKN yes"),
                    ("no_command", "TKN no"),
                    ("approve_command", "TKN approve"),
                    ("deny_command", "TKN deny"),
                    ("always_command", "TKN always"),
                    ("index", "1"),
                    ("total", "2"),
                ],
            );
            assert_ne!(
                resolved,
                format!("{{{key}}}"),
                "adapter source references Fluent key {key:?}, but it resolves to the missing-string sentinel (undefined or typo'd)"
            );
        }
    }

    #[tokio::test]
    async fn approval_resolution_requires_authorized_responder_and_destination() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "approval-id".to_string(),
            PendingApproval {
                sender: tx,
                destination: "room-a".to_string(),
                tool_name: "tool".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );

        let rejected_responder = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::Approve,
            false,
            "room-a",
        )
        .await;
        assert_eq!(rejected_responder, PendingApprovalResolution::Rejected);
        assert!(
            rejected_responder.suppresses_message(),
            "a rejected reply for a known approval must not reach normal dispatch"
        );
        assert!(pending.lock().await.contains_key("approval-id"));

        let rejected_destination = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::Deny,
            true,
            "room-b",
        )
        .await;
        assert_eq!(rejected_destination, PendingApprovalResolution::Rejected);
        assert!(
            rejected_destination.suppresses_message(),
            "a cross-destination reply for a known approval must not reach normal dispatch"
        );
        assert!(pending.lock().await.contains_key("approval-id"));

        let resolved = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::AlwaysApprove,
            true,
            "room-a",
        )
        .await;
        assert_eq!(resolved, PendingApprovalResolution::Resolved);
        assert!(resolved.suppresses_message());
        assert_eq!(
            rx.await.unwrap().response,
            ChannelApprovalResponse::AlwaysApprove
        );
        assert!(pending.lock().await.is_empty());

        let not_found = resolve_pending_approval(
            &pending,
            "missing-approval-id",
            ChannelApprovalResponse::Approve,
            true,
            "room-a",
        )
        .await;
        assert_eq!(not_found, PendingApprovalResolution::NotFound);
        assert!(
            !not_found.suppresses_message(),
            "ordinary text must continue when no pending approval owns its token"
        );
    }

    #[tokio::test]
    async fn approval_resolution_reports_closed_receiver_as_failure() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        pending.lock().await.insert(
            "approval-id".to_string(),
            PendingApproval {
                sender: tx,
                destination: "room-a".to_string(),
                tool_name: "tool".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: false,
            },
        );

        let resolution = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::Approve,
            true,
            "room-a",
        )
        .await;
        assert_eq!(resolution, PendingApprovalResolution::ReceiverClosed);
        assert!(
            resolution.suppresses_message(),
            "a consumed approval must not fall through after its receiver closes"
        );
        assert!(pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn approval_resolution_rejects_unoffered_action() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "approval-id".to_string(),
            PendingApproval {
                sender: tx,
                destination: "room-a".to_string(),
                tool_name: "tool".to_string(),
                offered_actions: Some(vec![
                    ChannelApprovalResponse::Approve,
                    ChannelApprovalResponse::Deny,
                ]),
                strict_session_prompt_approval: false,
            },
        );

        // A callback action that the card never offered must not consume the
        // pending approval or reach the receiver.
        let forged = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::AlwaysApprove,
            true,
            "room-a",
        )
        .await;
        assert_eq!(forged, PendingApprovalResolution::Rejected);
        assert!(pending.lock().await.contains_key("approval-id"));

        // An action the card did offer still resolves normally.
        let offered = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::Approve,
            true,
            "room-a",
        )
        .await;
        assert_eq!(offered, PendingApprovalResolution::Resolved);
        assert_eq!(rx.await.unwrap().response, ChannelApprovalResponse::Approve);
        assert!(pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn stale_always_does_not_consume_session_prompt_approval() {
        use zeroclaw_api::channel::ChannelApprovalResponse;

        let pending = tokio::sync::Mutex::new(std::collections::HashMap::new());
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(
            "approval-id".to_string(),
            PendingApproval {
                sender: tx,
                destination: "room-a".to_string(),
                tool_name: "session_prompt_set".to_string(),
                offered_actions: None,
                strict_session_prompt_approval: true,
            },
        );

        let resolution = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::AlwaysApprove,
            true,
            "room-a",
        )
        .await;
        assert_eq!(resolution, PendingApprovalResolution::Rejected);
        assert!(pending.lock().await.contains_key("approval-id"));
        assert!(rx.try_recv().is_err());

        let resolution = resolve_pending_approval(
            &pending,
            "approval-id",
            ChannelApprovalResponse::Approve,
            true,
            "room-a",
        )
        .await;
        assert_eq!(resolution, PendingApprovalResolution::Resolved);
        assert_eq!(rx.await.unwrap().response, ChannelApprovalResponse::Approve);
    }

    #[test]
    fn check_workspace_attachment_path_refuses_network_and_device_prefixes() {
        use std::path::Path;

        let workspace = tempfile::tempdir().unwrap();
        let workspace_canon = workspace.path().canonicalize().unwrap();
        for target in [
            r"\\server.invalid\share\image.png",
            r"\\server.invalid@80\share\image.png",
            r"\\?\UNC\server.invalid\share\image.png",
            r"\\.\pipe\example",
            "//server.invalid/share/image.png",
        ] {
            assert!(
                check_workspace_attachment_path(
                    Path::new(target),
                    workspace.path(),
                    &workspace_canon
                )
                .is_none(),
                "accepted {target}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn check_workspace_attachment_path_accepts_both_windows_disk_prefixes() {
        use std::path::Path;

        let workspace = Path::new(r"C:\workspace-alias");
        let workspace_canon = Path::new(r"\\?\C:\workspace");
        for target in [
            r"C:\workspace-alias\file.txt",
            r"\\?\C:\workspace-alias\file.txt",
            r"C:\workspace\file.txt",
            r"\\?\C:\workspace\file.txt",
            r"file.txt",
        ] {
            let (_, relative) =
                check_workspace_attachment_path(Path::new(target), workspace, workspace_canon)
                    .unwrap_or_else(|| panic!("refused {target}"));
            assert_eq!(relative, Path::new("file.txt"), "{target}");
        }

        for target in [r"D:\workspace\file.txt", r"C:workspace\file.txt"] {
            assert!(
                check_workspace_attachment_path(Path::new(target), workspace, workspace_canon)
                    .is_none(),
                "accepted {target}"
            );
        }
    }

    #[test]
    fn read_workspace_attachment_limited_rejects_paths_before_opening() {
        use std::io::{Error, ErrorKind};

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let outside = workspace.join("..").join("missing.txt");
        for target in [
            outside.to_str().unwrap(),
            r"file://\\server.invalid\share\image.png",
            r"/workspace/\\server.invalid@80\share\image.png",
        ] {
            let result = read_workspace_attachment_limited(Some(&workspace), target, 64);
            let err = result.err().expect("target must be refused");
            assert!(
                err.to_string().contains("resolves outside workspace"),
                "{err}"
            );
        }

        let result = read_workspace_attachment_limited(Some(&workspace), "missing.txt", 64);
        let err = result.err().expect("file should be missing");
        assert_eq!(
            err.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_workspace_attachment_limited_refuses_an_alias_outside_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("file.txt"), b"inside").unwrap();
        let alias = root.path().join("outside-alias");
        std::os::unix::fs::symlink(&workspace, &alias).unwrap();
        let target = alias.join("file.txt");

        let result =
            read_workspace_attachment_limited(Some(&workspace), target.to_str().unwrap(), 64);
        let err = result.err().expect("external alias must be refused");
        assert!(
            err.to_string().contains("resolves outside workspace"),
            "{err}"
        );
    }

    #[test]
    fn read_workspace_attachment_limited_confines_handle_and_bounds_size() {
        let root = tempfile::tempdir().unwrap();
        let ws = root.path().join("workspace");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        let inside = ws.join("sub/report.txt");
        std::fs::write(&inside, b"hello").unwrap();
        let outside = root.path().join("secret.txt");
        std::fs::write(&outside, b"secret").unwrap();

        // No workspace configured -> fail closed
        assert!(read_workspace_attachment_limited(None, inside.to_str().unwrap(), 64).is_err());

        // Inside workspace (relative, /workspace/, absolute) -> read from handle
        for target in [
            "sub/report.txt",
            "/workspace/sub/report.txt",
            inside.to_str().unwrap(),
        ] {
            let opened = read_workspace_attachment_limited(Some(&ws), target, 5).unwrap();
            assert_eq!(opened.file_name, "report.txt");
            assert_eq!(opened.bytes, b"hello");
        }

        // Exact size boundary: 5 bytes passes at max=5, fails at max=4.
        assert!(read_workspace_attachment_limited(Some(&ws), "sub/report.txt", 4).is_err());

        // Directory is not a regular file -> rejected
        assert!(read_workspace_attachment_limited(Some(&ws), "sub", 64).is_err());

        // Outside workspace (absolute and traversal) -> rejected
        assert!(
            read_workspace_attachment_limited(Some(&ws), outside.to_str().unwrap(), 64).is_err()
        );
        assert!(read_workspace_attachment_limited(Some(&ws), "../secret.txt", 64).is_err());
        assert!(
            read_workspace_attachment_limited(Some(&ws), "/workspace/../secret.txt", 64).is_err()
        );

        #[cfg(unix)]
        {
            let link = ws.join("escape.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(read_workspace_attachment_limited(Some(&ws), "escape.txt", 64).is_err());

            // Replacing a workspace file with an escaping symlink before read fails closed.
            let swapped = ws.join("swap.txt");
            std::fs::write(&swapped, b"safe").unwrap();
            assert_eq!(
                read_workspace_attachment_limited(Some(&ws), "swap.txt", 64)
                    .unwrap()
                    .bytes,
                b"safe"
            );
            std::fs::remove_file(&swapped).unwrap();
            std::os::unix::fs::symlink(&outside, &swapped).unwrap();
            assert!(read_workspace_attachment_limited(Some(&ws), "swap.txt", 64).is_err());

            // Non-canonical (symlinked) workspace_dir still accepts absolute paths
            // spelled with either the symlinked or canonical workspace prefix.
            let ws_alias = root.path().join("ws-symlink");
            std::os::unix::fs::symlink(&ws, &ws_alias).unwrap();
            let aliased_abs = ws_alias.join("sub/report.txt");
            // On macOS the temporary root may itself use /var -> /private/var.
            // Exercise the promised canonical spelling, not a third alias.
            let canonical_inside = std::fs::canonicalize(&inside).unwrap();
            assert_eq!(
                read_workspace_attachment_limited(
                    Some(&ws_alias),
                    aliased_abs.to_str().unwrap(),
                    64
                )
                .unwrap()
                .bytes,
                b"hello"
            );
            assert_eq!(
                read_workspace_attachment_limited(
                    Some(&ws_alias),
                    canonical_inside.to_str().unwrap(),
                    64
                )
                .unwrap()
                .bytes,
                b"hello"
            );

            // FIFO inside workspace must fail promptly via O_NONBLOCK open
            // rather than blocking indefinitely (assert bounded completion time).
            let fifo = ws.join("pipe.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo should exist on unix");
            assert!(status.success());
            let ws_for_fifo = ws.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let res = read_workspace_attachment_limited(Some(&ws_for_fifo), "pipe.fifo", 64);
                let _ = tx.send(res.is_err());
            });
            let is_err = rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("opening a workspace FIFO must return promptly without blocking");
            assert!(
                is_err,
                "workspace FIFO must be rejected as non-regular file"
            );
        }
    }
}

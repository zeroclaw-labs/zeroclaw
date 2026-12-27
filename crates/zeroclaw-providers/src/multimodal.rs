use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Client;
use sha2::{Digest as _, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroclaw_api::media::{
    AttachmentKind, AttachmentReference, PROVIDER_IMAGE_MIME_TYPES, image_mime_from_extension,
    image_mime_from_magic, is_provider_image_mime,
};
use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_api::tool_carrier::{
    CarrierKind, CarrierParts, classify, image_refs, is_tool_result_carrier, rebuild_carrier,
    render_prompt_tool_carrier,
};
use zeroclaw_config::schema::MultimodalConfig;

pub const IMAGE_MARKER_PREFIX: &str = "[IMAGE:";

/// Maximum byte length for a single image marker candidate, enforced before any
/// allocation or owned copy is made.
///
/// This is a hard sanity guard enforced in `parse_image_markers` before
/// `collapse_wrapped_marker` or any other owned-copy operation runs. A marker
/// candidate whose UTF-8 byte length exceeds this ceiling is classified from
/// a bounded prefix. Image-shaped spans are replaced with a fixed refusal note,
/// while ordinary placeholder/prose markers remain verbatim. The oversized
/// image body never reaches downstream validation or normalization.
///
/// The ceiling is deliberately set well above any legitimate configured
/// `max_image_size_mb` (which clamps at 20 MiB decoded → ~27 MB base64 encoded)
/// to avoid false rejections while still bounding parser-internal allocations
/// against pathological input.
/// Hard sanity ceiling on a single `[IMAGE:...]` marker span. Well above any
/// legitimate configured `max_image_size_mb` (clamped at 20 MiB decoded),
/// yet small enough that a pathological marker cannot dominate memory before
/// a ceiling refuses it. `pub(crate)` so the Anthropic adapter's regressions
/// can pin tool-result behavior against the same bound.
pub(crate) const MAX_IMAGE_MARKER_BYTES: usize = 50 * 1024 * 1024; // 50 MiB

/// Bounds for the content-validation decode in
/// [`validate_image_content_with_projection`].
/// Vision providers downscale well below this, so a legitimate attachment is
/// never rejected by these caps — they exist so a small payload declaring huge
/// dimensions is refused instead of allocated.
const MAX_DECODED_IMAGE_DIMENSION: u32 = 16_384;
const MAX_DECODED_IMAGE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

/// Aggregate decode budget for one `prepare_messages_for_provider` call.
/// Once cumulative decoded allocations reach this threshold, remaining
/// candidate images are skipped. This bounds total resource consumption
/// when many images are present in history.
const AGGREGATE_DECODE_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

/// Slack added to the base64 length ceiling in [`normalize_data_uri`].
///
/// The ceiling is derived from the configured decoded limit, so it must never
/// reject a payload that `validate_size` would have accepted. Base64 rounds up
/// to a 4-character group and adds up to two padding characters, and a data URI
/// may carry incidental whitespace inside the payload. A small fixed allowance
/// absorbs all of that; the decoded size is still checked exactly afterwards, so
/// this only affects which of the two errors an over-limit payload reports.
const BASE64_LENGTH_SLACK_BYTES: usize = 64;

/// Extra bytes added to the source-length ceiling in [`normalize_data_uri`] to
/// cover the `data:` scheme prefix, the MIME type, the `;base64` parameter,
/// the `,` separator, and any insignificant whitespace before the payload.
/// Together with [`BASE64_LENGTH_SLACK_BYTES`] this keeps the entry-point check
/// generous enough to never reject a valid marker while still bounding the
/// source string before any allocation proportional to it occurs.
const DATA_URI_HEADER_SLACK_BYTES: usize = 256;

/// Turn-local PNG attachments are shorter-lived than the local image cache.
const EPHEMERAL_PNG_REFERENCE_PREFIX: &str = "zeroclaw-ephemeral-png:";
const EPHEMERAL_PNG_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const EPHEMERAL_PNG_MAX_COUNT: usize = 32;
const EPHEMERAL_PNG_INPUT: &str = "[ephemeral PNG]";

#[derive(Default)]
struct EphemeralPngRegistry {
    images: HashMap<String, Arc<Vec<u8>>>,
    bytes: usize,
}

impl EphemeralPngRegistry {
    fn register(&mut self, bytes: Vec<u8>) -> anyhow::Result<String> {
        validate_size(
            EPHEMERAL_PNG_INPUT,
            bytes.len(),
            MAX_PROVIDER_IMAGE_RAW_BYTES,
        )?;
        let mime = detect_mime(None, &bytes, None).unwrap_or_else(|| "unknown".to_string());
        if mime != "image/png" {
            return Err(MultimodalError::UnsupportedMime {
                input: EPHEMERAL_PNG_INPUT.to_string(),
                mime,
            }
            .into());
        }
        validate_mime(EPHEMERAL_PNG_INPUT, &mime)?;
        let next_bytes = self
            .bytes
            .checked_add(bytes.len())
            .ok_or_else(|| anyhow::Error::msg("ephemeral PNG aggregate size limit exceeded"))?;
        if self.images.len() >= EPHEMERAL_PNG_MAX_COUNT {
            anyhow::bail!("ephemeral PNG attachment count limit exceeded");
        }
        if next_bytes > EPHEMERAL_PNG_MAX_TOTAL_BYTES {
            anyhow::bail!("ephemeral PNG aggregate size limit exceeded");
        }
        let reference = loop {
            let candidate = format!(
                "{EPHEMERAL_PNG_REFERENCE_PREFIX}{}",
                uuid::Uuid::new_v4().simple()
            );
            if !self.images.contains_key(&candidate) {
                break candidate;
            }
        };
        self.bytes = next_bytes;
        self.images.insert(reference.clone(), Arc::new(bytes));
        Ok(reference)
    }

    fn get(&self, reference: &str) -> Option<Arc<Vec<u8>>> {
        self.images.get(reference).cloned()
    }
}

tokio::task_local! {
    static EPHEMERAL_PNG_REGISTRY: std::cell::RefCell<EphemeralPngRegistry>;
}

// Counts full decodes performed by `validate_image_content`.
//
// Budget exhaustion is observable two ways — an image can be skipped because it
// was rejected *before* decoding, or skipped after being decoded and found too
// large. Both look identical in the prepared output, so asserting on the output
// alone cannot tell "never decoded" from "decoded then discarded". The latter is
// the bug this counter exists to catch.
//
// Task-local rather than process-global: the suite runs tests concurrently and
// many of them decode images, so a global counter would also see their decodes.
// Each observing test scopes its own counter; tests that do not opt in leave it
// unset. A plain comment because doc comments do not attach to a macro
// invocation.
#[cfg(test)]
tokio::task_local! {
    static DECODE_CALLS: std::sync::atomic::AtomicUsize;
    /// Counts calls to `STANDARD.decode` inside `normalize_data_uri` — a seam
    /// that is distinct from the pixel-decoder counter. The encoded-length
    /// ceiling must fire before this is incremented; if it does not, any
    /// oversized input would arrive here and be charged to this counter.
    static BASE64_DECODE_CALLS: std::sync::atomic::AtomicUsize;
    /// Counts candidate bytes the parser took ownership of (one add per
    /// collected `refs` entry). Counting and selection passes must run without
    /// owning candidate bodies — only the chosen set may materialize — so a
    /// production-path test can observe this counter to prove no pass before
    /// the cap decision collected attacker-sized spans.
    static CANDIDATE_OWNERSHIP_BYTES: std::sync::atomic::AtomicUsize;
}

/// Records one decode against the ambient counter, if a test installed one.
#[cfg(test)]
fn record_decode_call() {
    let _ = DECODE_CALLS.try_with(|calls| {
        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

/// Records one base64-decode call against the ambient counter, if installed.
#[cfg(test)]
fn record_base64_decode_call() {
    let _ = BASE64_DECODE_CALLS.try_with(|calls| {
        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

/// Records `bytes` of candidate ownership against the ambient counter, if a
/// test installed one.
#[cfg(test)]
fn record_candidate_ownership(bytes: usize) {
    let _ = CANDIDATE_OWNERSHIP_BYTES.try_with(|owned| {
        owned.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    });
}

/// Per-path cache for resolved local image data URIs. Keyed by absolute
/// path; stores `(len, mtime)` for freshness checks (`(0, 0)` sentinel
/// = immutable upload). LRU evicts by both entry count and total bytes.
#[derive(Debug, Default)]
pub struct LocalImageCache {
    entries: HashMap<String, (u64, i64, String)>,
    order: std::collections::VecDeque<String>,
    bytes: usize,
    reported_failures: std::collections::VecDeque<([u8; 32], &'static str)>,
}

const LOCAL_IMAGE_CACHE_MAX_ENTRIES: usize = 32;
const LOCAL_IMAGE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const REPORTED_IMAGE_FAILURE_MAX_ENTRIES: usize = 32;

impl LocalImageCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&mut self, path: &str, len: u64, mtime: i64) -> Option<&str> {
        let (cached_len, cached_mtime, _) = self.entries.get(path)?;
        let immutable = *cached_len == 0 && *cached_mtime == 0;
        let fresh = *cached_len == len && *cached_mtime == mtime;
        if !immutable && !fresh {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|p| p == path) {
            let key = self.order.remove(pos).expect("position valid");
            self.order.push_back(key);
        }
        self.entries.get(path).map(|(_, _, uri)| uri.as_str())
    }

    fn insert(&mut self, path: String, len: u64, mtime: i64, data_uri: String) {
        if let Some((_, _, old)) = self.entries.remove(&path) {
            self.bytes = self.bytes.saturating_sub(old.len());
            if let Some(pos) = self.order.iter().position(|p| p == &path) {
                self.order.remove(pos);
            }
        }
        self.bytes += data_uri.len();
        self.entries.insert(path.clone(), (len, mtime, data_uri));
        self.order.push_back(path);
        while self.entries.len() > LOCAL_IMAGE_CACHE_MAX_ENTRIES
            || self.bytes > LOCAL_IMAGE_CACHE_MAX_BYTES
        {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            if let Some((_, _, uri)) = self.entries.remove(&victim) {
                self.bytes = self.bytes.saturating_sub(uri.len());
            }
        }
    }

    fn should_report_failure(&mut self, reference: &str, failure_kind: &'static str) -> bool {
        let reference_key = image_failure_reference_key(reference);
        if let Some(position) =
            self.reported_failures
                .iter()
                .position(|(reported_reference, reported_kind)| {
                    *reported_reference == reference_key && *reported_kind == failure_kind
                })
        {
            if let Some(key) = self.reported_failures.remove(position) {
                self.reported_failures.push_back(key);
            }
            return false;
        }

        let key = (reference_key, failure_kind);
        self.reported_failures.push_back(key);
        while self.reported_failures.len() > REPORTED_IMAGE_FAILURE_MAX_ENTRIES {
            self.reported_failures.pop_front();
        }
        true
    }

    fn clear_reported_failures(&mut self, reference: &str) {
        if self.reported_failures.is_empty() {
            return;
        }
        let reference_key = image_failure_reference_key(reference);
        self.reported_failures
            .retain(|(reported_reference, _)| *reported_reference != reference_key);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn image_failure_reference_key(reference: &str) -> [u8; 32] {
    Sha256::digest(reference.as_bytes()).into()
}

#[derive(Debug, Clone)]
pub struct PreparedMessages {
    pub messages: Vec<ChatMessage>,
    pub contains_images: bool,
    /// Normalized image identities in the final provider-visible request.
    pub submitted_image_ids: Vec<ProviderImageId>,
    /// Submitted identities explicitly present in the newest user turn.
    pub newest_user_image_ids: Vec<ProviderImageId>,
}

/// Stable identity for one normalized provider-visible image reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProviderImageId([u8; 32]);

impl ProviderImageId {
    fn from_reference(reference: &str) -> Self {
        Self(Sha256::digest(reference.as_bytes()).into())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MultimodalError {
    #[error("multimodal image limit exceeded: max_images={max_images}, found={found}")]
    TooManyImages { max_images: usize, found: usize },

    #[error(
        "multimodal image size limit exceeded for '{input}': {size_bytes} bytes > {max_bytes} bytes"
    )]
    ImageTooLarge {
        input: String,
        size_bytes: usize,
        max_bytes: usize,
    },

    #[error("multimodal image MIME type is not allowed for '{input}': {mime}")]
    UnsupportedMime { input: String, mime: String },

    #[error("multimodal remote image fetch is disabled for '{input}'")]
    RemoteFetchDisabled { input: String },

    #[error("multimodal image source not found or unreadable: '{input}'")]
    ImageSourceNotFound { input: String },

    #[error("invalid multimodal image marker '{input}': {reason}")]
    InvalidMarker { input: String, reason: String },

    #[error("failed to download remote image '{input}': {reason}")]
    RemoteFetchFailed { input: String, reason: String },

    #[error("failed to read local image '{input}': {reason}")]
    LocalReadFailed { input: String, reason: String },

    #[error("multimodal image content is not a decodable {mime} image for '{input}': {reason}")]
    CorruptImage {
        input: String,
        mime: String,
        reason: String,
    },
}

/// Why a candidate image reference cannot be sent as an inline base64 image
/// block.
///
/// Deliberately a small copy type rather than a [`MultimodalError`]: the
/// checker below runs over the whole replayed conversation on every turn, and
/// an owned error would allocate for every rejected reference on that path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageDataUriRejection {
    /// Not a `data:` URI at all — a filesystem path, an `http(s)` URL, or prose.
    NotADataUri,
    /// A `data:` URI whose header does not declare `;base64`.
    NotBase64Encoded,
    /// Media type outside [`PROVIDER_IMAGE_MIME_TYPES`].
    UnsupportedMediaType,
    /// Payload is empty or is not canonical padded base64.
    MalformedBase64,
    /// Encoded payload exceeds the caller's per-image ceiling.
    TooLarge,
}

impl std::fmt::Display for ImageDataUriRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::NotADataUri => "not a base64 data URI",
            Self::NotBase64Encoded => "data URI is not base64-encoded",
            Self::UnsupportedMediaType => "unsupported image media type",
            Self::MalformedBase64 => "malformed base64 payload",
            Self::TooLarge => "image payload exceeds the per-image ceiling",
        };
        f.write_str(reason)
    }
}

/// Per-image ceiling on the **base64-encoded** payload length accepted by
/// `split_base64_image_data_uri`: 10 MB. Measured on the encoded payload,
/// unlike the multimodal config's `max_image_size_mb`, which bounds decoded
/// bytes. MB is read as 1024 * 1024, the same way `max_image_size_mb` reads
/// it, so the two ceilings stay consistent with each other. Anthropic
/// documents 10 MB encoded as its per-image limit for the direct API; its
/// separate per-request budget (32 MB across all images) is not enforced
/// here. The adapters pass this same const so the structural check, the
/// adapter sweeps and the resolvability count cannot drift apart on what an
/// image may weigh.
pub(crate) const MAX_ENCODED_IMAGE_PAYLOAD_BYTES: usize = 10 * 1024 * 1024;
/// Maximum raw image bytes that fit within the provider payload ceiling after
/// padded base64 encoding.
pub const MAX_PROVIDER_IMAGE_RAW_BYTES: usize = (MAX_ENCODED_IMAGE_PAYLOAD_BYTES / 4) * 3;

pub async fn scope_ephemeral_images<F>(future: F) -> F::Output
where
    F: std::future::Future,
{
    if EPHEMERAL_PNG_REGISTRY.try_with(|_| ()).is_ok() {
        future.await
    } else {
        EPHEMERAL_PNG_REGISTRY
            .scope(
                std::cell::RefCell::new(EphemeralPngRegistry::default()),
                future,
            )
            .await
    }
}

pub fn register_ephemeral_png(bytes: Vec<u8>) -> anyhow::Result<String> {
    EPHEMERAL_PNG_REGISTRY
        .try_with(|registry| registry.borrow_mut().register(bytes))
        .map_err(|_| {
            anyhow::Error::msg("ephemeral PNG registration requires an active turn scope")
        })?
}

/// Splits a `data:` image reference into its media type and base64 payload,
/// checking the structure without decoding it.
///
/// Both halves of the returned pair borrow from `candidate`; a caller that
/// needs an owned lowercase media type allocates it once when it builds its
/// wire block. `encoded_ceiling` is measured on the **encoded** payload
/// length, unlike `max_bytes` elsewhere in this module, which counts decoded
/// bytes.
///
/// This performs no decoding, no filesystem access and no network I/O on
/// purpose. Provider adapters call it while converting an entire replayed
/// history on every turn, so decoding here would mean re-decoding and
/// re-encoding every image in the conversation once per turn.
///
/// It splits and structurally checks. It does not claim the payload decodes to
/// a real image — nothing short of an image decoder can claim that.
pub(crate) fn split_base64_image_data_uri(
    candidate: &str,
    encoded_ceiling: usize,
) -> Result<(&str, &str), ImageDataUriRejection> {
    let rest = candidate
        .strip_prefix("data:")
        .ok_or(ImageDataUriRejection::NotADataUri)?;
    let Some(comma) = rest.find(',') else {
        return Err(ImageDataUriRejection::NotADataUri);
    };

    let header = rest.get(..comma).expect("comma is on a UTF-8 boundary");
    let payload = rest
        .get(comma + 1..)
        .expect("comma is on a UTF-8 boundary")
        .trim();

    // Matched case-sensitively, exactly as `normalize_data_uri` does, but on a
    // whole parameter rather than a substring. `contains(";base64")` also
    // accepted `;base64foo`, which the Anthropic adapter's residual sweep
    // declines to sweep because it requires an exact `base64` parameter — so
    // such a header fell between the two and left raw base64 in a text position.
    // The parameter may sit anywhere in the list, which is what the sweep allows.
    if !header
        .split(';')
        .skip(1)
        .any(|parameter| parameter == "base64")
    {
        return Err(ImageDataUriRejection::NotBase64Encoded);
    }

    let media_type = header.split(';').next().unwrap_or_default().trim();
    if !PROVIDER_IMAGE_MIME_TYPES
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(media_type))
    {
        return Err(ImageDataUriRejection::UnsupportedMediaType);
    }

    // Checked before the character scan so an oversized payload costs one
    // comparison rather than a full pass.
    if payload.len() > encoded_ceiling {
        return Err(ImageDataUriRejection::TooLarge);
    }

    if !is_canonical_base64_payload(payload) {
        return Err(ImageDataUriRejection::MalformedBase64);
    }

    Ok((media_type, payload))
}

/// True when `payload` is canonical padded base64 in the standard alphabet:
/// non-empty, a multiple of four characters, at most two trailing `=`, and the
/// padding bits of the final quartet zero.
///
/// The final-quartet check is what stops a payload like `AB==` — correct
/// length, legal characters — from passing here and then failing a strict
/// decoder on the provider's side.
fn is_canonical_base64_payload(payload: &str) -> bool {
    if payload.is_empty() || !payload.len().is_multiple_of(4) {
        return false;
    }

    let bytes = payload.as_bytes();
    let pad = bytes.iter().rev().take_while(|b| **b == b'=').count();
    if pad > 2 {
        return false;
    }

    let body = &bytes[..bytes.len() - pad];
    if !body.iter().all(|b| is_standard_base64_char(*b)) {
        return false;
    }

    // `len % 4 == 0` and non-empty means `len >= 4`, so with `pad <= 2` the
    // body always has at least the two characters indexed below.
    match pad {
        // `xyz=` carries 18 bits of payload in 24 bits of encoding: the last
        // character must have its low two bits clear.
        1 => matches!(
            body[body.len() - 1],
            b'A' | b'E'
                | b'I'
                | b'M'
                | b'Q'
                | b'U'
                | b'Y'
                | b'c'
                | b'g'
                | b'k'
                | b'o'
                | b's'
                | b'w'
                | b'0'
                | b'4'
                | b'8'
        ),
        // `xy==` carries 12 bits: the last character must have its low four
        // bits clear.
        2 => matches!(body[body.len() - 1], b'A' | b'Q' | b'g' | b'w'),
        _ => true,
    }
}

fn is_standard_base64_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/'
}

fn is_loadable_image_reference(candidate: &str) -> bool {
    candidate.starts_with('/')
        || candidate.starts_with("http://")
        || candidate.starts_with("https://")
        || candidate.starts_with("data:")
        || is_windows_path(candidate)
        || is_windows_unc_path(candidate)
}

const REJECTED_IMAGE_MARKER_NOTE: &str = "[image omitted: image marker exceeds safety limit]";

/// Outcome of classifying a marker span from its bounded collapsed prefix.
enum MarkerSpanClass {
    /// A loadable reference shape, decided within the prefix.
    Loadable,
    /// Ordinary prose — placeholder markers, relative paths, free text.
    Prose,
    /// Image-shaped but not decidable within the prefix: a UNC span whose
    /// server component pushes the share separator past the prefix limit.
    /// Only UNC can land here — every other shape is decided by its first
    /// few bytes. Treated as a rejected reference, never as prose: the
    /// alternative would forward an attacker-sized image-shaped span
    /// verbatim into provider-visible text.
    Undecidable,
}

/// Classify a marker span without owning its attacker-sized body.
///
/// The regular parser collapses line wrapping and trims the collapsed
/// candidate before classifying it, so the bounded prefix here must follow
/// the same rules: leading whitespace never consumes prefix budget (it would
/// be trimmed away by the full check anyway, and a span padded past the limit
/// would otherwise classify as prose and be forwarded verbatim), and
/// whitespace after a newline is collapsed. Every supported absolute
/// reference shape is then identifiable from this bounded prefix. The limit
/// covers the longest classification decision any legal reference needs — a
/// UNC path `\\<253-byte DNS hostname>\<share>` requires 257 bytes to decide,
/// so the prefix is sized with margin rather than exactly.
///
/// A span that starts as a UNC reference but is still undecided when the
/// prefix runs out returns [`MarkerSpanClass::Undecidable`] — the full span
/// might be a legal reference (the share separator sits past the limit) or
/// might have no share at all (prose). Deciding it either way would need the
/// whole span, so the caller refuses it: classifying an image-shaped span as
/// prose forwards its raw body into provider-visible text, while refusing it
/// only drops an image no legal configuration could have produced (a server
/// name beyond any hostname limit).
fn marker_span_class(raw: &str) -> MarkerSpanClass {
    const PREFIX_LIMIT: usize = 512;

    let mut prefix = String::with_capacity(PREFIX_LIMIT);
    let mut skip_ws = false;
    let mut truncated = false;
    for ch in raw.chars() {
        if ch == '\n' || ch == '\r' {
            skip_ws = true;
            continue;
        }
        if skip_ws {
            if ch.is_whitespace() {
                continue;
            }
            skip_ws = false;
        }
        // Leading whitespace is free: the full check trims the collapsed
        // candidate, so a span padded past the prefix limit still has to
        // classify by what follows the padding, not by the padding itself.
        if prefix.is_empty() && ch.is_whitespace() {
            continue;
        }
        if prefix.len().saturating_add(ch.len_utf8()) > PREFIX_LIMIT {
            truncated = true;
            break;
        }
        prefix.push(ch);
    }

    let trimmed = prefix.trim();
    if is_loadable_image_reference(trimmed) {
        return MarkerSpanClass::Loadable;
    }
    if truncated && trimmed.starts_with(r"\\") {
        return MarkerSpanClass::Undecidable;
    }
    MarkerSpanClass::Prose
}

/// Returns true for Windows-style absolute paths like `C:\…` or `D:/…`.
fn is_windows_path(candidate: &str) -> bool {
    let mut chars = candidate.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    let Some(second) = chars.next() else {
        return false;
    };
    if second != ':' {
        return false;
    }
    matches!(chars.next(), Some('\\') | Some('/'))
}

fn is_windows_unc_path(candidate: &str) -> bool {
    let Some(rest) = candidate.strip_prefix(r"\\") else {
        return false;
    };
    if rest.starts_with('?') || rest.starts_with('.') {
        return false;
    }
    let mut parts = rest.splitn(2, ['\\', '/']);
    let server = parts.next().unwrap_or("");
    let share = parts.next().unwrap_or("");
    !server.is_empty() && !share.is_empty()
}

fn collapse_wrapped_marker(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\n') && !raw.contains('\r') {
        return Cow::Borrowed(raw.trim());
    }
    let mut out = String::with_capacity(raw.len());
    let mut skip_ws = false;
    for ch in raw.chars() {
        if ch == '\n' || ch == '\r' {
            skip_ws = true;
            continue;
        }
        if skip_ws {
            if ch.is_whitespace() {
                continue;
            }
            skip_ws = false;
        }
        out.push(ch);
    }
    Cow::Owned(trim_string_in_place(out))
}

fn trim_string_in_place(mut value: String) -> String {
    let start = value.len() - value.trim_start().len();
    let end = value.trim_end().len();
    let start = start.min(end);
    value.truncate(end);
    if start > 0 {
        value.drain(..start);
    }
    value
}

/// True when `content` holds an image marker, terminated or not.
///
/// This is how a provider adapter tells *residue of this crate's own marker
/// normalization* from a data URI the author wrote deliberately. An
/// Bounded unterminated markers are copied through by
/// [`parse_image_markers`] verbatim, prefix included, so the prefix is present
/// in both the input and cleaned output whenever residue is possible. An
/// over-ceiling unterminated marker is replaced by a fixed note instead.
pub(crate) fn carries_image_marker(content: &str) -> bool {
    content.contains(IMAGE_MARKER_PREFIX)
}

#[derive(Default)]
struct ParsedImageMarkers {
    cleaned: String,
    refs: Vec<String>,
    loadable_count: usize,
    rejected_count: usize,
    /// Bytes retained as text before the cleaned output's outer trim.
    text_bytes: usize,
    /// Byte offsets `(marker_start, end)` of each under-ceiling loadable
    /// marker, in document order. Positions into the borrowed input, not
    /// owned bodies — they let a caller select a subset of the loadable set
    /// (the per-image cap trim keeps the newest `k`) without the parser
    /// having materialized any of them.
    loadable_spans: Vec<(usize, usize)>,
}

/// What a [`parse_image_markers_inner`] call may own.
///
/// Classification always runs on borrowed spans, so the counting passes in
/// [`ParseMode::Scan`] never materialize candidate bodies — a message full of
/// large-but-under-ceiling markers cannot allocate through a count, no matter
/// how many counting rounds run before the cap is applied. Callers that only
/// rewrite text (stale-history stripping, age trimming) use
/// [`ParseMode::RewriteOnly`] for the same reason: the rewritten text carries
/// no attacker-sized copies either. Only normalization, which must hand the
/// reference downstream, collects candidates — and by then the cap has
/// already chosen the surviving set.
enum ParseMode {
    /// Count loadable and rejected markers. Builds no text and owns no
    /// candidate bodies — it records only borrowed span offsets.
    Scan,
    /// Rewrite the text — loadable markers removed, over-ceiling markers
    /// replaced — but collect no candidate bodies.
    RewriteOnly,
    /// Rewrite the text and collect the loadable candidate bodies for
    /// normalization.
    RewriteAndCollect,
}

fn retain_marker_text(
    cleaned: &mut String,
    materialize: bool,
    text_bytes: &mut usize,
    retained_ends_with_whitespace: &mut Option<bool>,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    if materialize {
        cleaned.push_str(text);
    }
    *text_bytes += text.len();
    *retained_ends_with_whitespace = text.chars().last().map(char::is_whitespace);
}

fn push_rejected_image_marker(
    cleaned: &mut String,
    materialize: bool,
    text_bytes: &mut usize,
    retained_ends_with_whitespace: &mut Option<bool>,
) {
    if matches!(retained_ends_with_whitespace, Some(false)) {
        if materialize {
            cleaned.push(' ');
        }
        *text_bytes += 1;
    }
    if materialize {
        cleaned.push_str(REJECTED_IMAGE_MARKER_NOTE);
    }
    *text_bytes += REJECTED_IMAGE_MARKER_NOTE.len();
    *retained_ends_with_whitespace = Some(false);
}

fn parse_image_markers_inner(content: &str, mode: ParseMode) -> ParsedImageMarkers {
    let materialize = !matches!(mode, ParseMode::Scan);
    let collect_refs = matches!(mode, ParseMode::RewriteAndCollect);
    let mut refs = Vec::new();
    // Do not reserve from the complete untrusted message. A rejected marker
    // can dominate `content.len()`, while the retained output is only the
    // surrounding prose plus a fixed sentinel.
    let mut cleaned = String::new();
    let mut loadable_count = 0usize;
    let mut rejected_count = 0usize;
    let mut text_bytes = 0usize;
    let mut retained_ends_with_whitespace = None;
    let mut loadable_spans: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel_start) = content
        .get(cursor..)
        .expect("cursor is on a UTF-8 boundary")
        .find(IMAGE_MARKER_PREFIX)
    {
        let start = cursor + rel_start;
        retain_marker_text(
            &mut cleaned,
            materialize,
            &mut text_bytes,
            &mut retained_ends_with_whitespace,
            content
                .get(cursor..start)
                .expect("marker start is on a UTF-8 boundary"),
        );

        let marker_start = start + IMAGE_MARKER_PREFIX.len();
        let Some(rel_end) = content
            .get(marker_start..)
            .expect("marker start is on a UTF-8 boundary")
            .find(']')
        else {
            let marker_len = content.len() - marker_start;
            if marker_len > MAX_IMAGE_MARKER_BYTES {
                rejected_count += 1;
                push_rejected_image_marker(
                    &mut cleaned,
                    materialize,
                    &mut text_bytes,
                    &mut retained_ends_with_whitespace,
                );
            } else {
                retain_marker_text(
                    &mut cleaned,
                    materialize,
                    &mut text_bytes,
                    &mut retained_ends_with_whitespace,
                    content
                        .get(start..)
                        .expect("marker start is on a UTF-8 boundary"),
                );
            }
            cursor = content.len();
            break;
        };

        let end = marker_start + rel_end;

        // Bound the candidate span before it is copied.
        //
        // `collapse_wrapped_marker` owns the span (twice, for a line-wrapped
        // marker: a build buffer plus the trimmed result), and every downstream
        // ceiling — the data-URI source check, the base64 encoded check, the
        // decoded-size check — runs on that owned copy. A pathological marker
        // would therefore be materialized several times over before anything
        // rejected it. Checking the borrowed span here keeps the parser's own
        // allocations bounded regardless of what the caller does later.
        //
        // A syntactically loadable over-ceiling reference is rejected here and
        // replaced with fixed text, and so is an undecidable image-shaped one
        // — preserving either verbatim would forward an attacker-sized body
        // as provider-visible prose. Placeholder/prose markers retain their
        // historical literal treatment.
        if end - marker_start > MAX_IMAGE_MARKER_BYTES {
            match marker_span_class(
                content
                    .get(marker_start..end)
                    .expect("marker bounds are on UTF-8 boundaries"),
            ) {
                MarkerSpanClass::Prose => {
                    retain_marker_text(
                        &mut cleaned,
                        materialize,
                        &mut text_bytes,
                        &mut retained_ends_with_whitespace,
                        content
                            .get(start..=end)
                            .expect("marker bounds are on UTF-8 boundaries"),
                    );
                }
                MarkerSpanClass::Loadable | MarkerSpanClass::Undecidable => {
                    rejected_count += 1;
                    push_rejected_image_marker(
                        &mut cleaned,
                        materialize,
                        &mut text_bytes,
                        &mut retained_ends_with_whitespace,
                    );
                }
            }
            cursor = end + 1;
            continue;
        }

        // Classify on the borrowed span here as well — the same boundary the
        // over-ceiling check above relies on — so counting and rewriting
        // never pay for a candidate the cap might not keep. `refs` receives
        // the collapsed body only when the caller will actually normalize it;
        // because both decisions share one classifier, a count can never
        // disagree with the later selection over the same span. An
        // undecidable image-shaped span is refused with the same fixed note
        // rather than preserved verbatim: its body is attacker-controlled
        // text wearing an image marker's shape.
        match marker_span_class(
            content
                .get(marker_start..end)
                .expect("marker bounds are on UTF-8 boundaries"),
        ) {
            MarkerSpanClass::Prose => {
                // Preserve the original marker text (placeholders like
                // `[IMAGE:...]` or `[IMAGE:<path>]` should survive as prose
                // rather than triggering a loader error).
                retain_marker_text(
                    &mut cleaned,
                    materialize,
                    &mut text_bytes,
                    &mut retained_ends_with_whitespace,
                    content
                        .get(start..=end)
                        .expect("marker bounds are on UTF-8 boundaries"),
                );
            }
            MarkerSpanClass::Undecidable => {
                rejected_count += 1;
                push_rejected_image_marker(
                    &mut cleaned,
                    materialize,
                    &mut text_bytes,
                    &mut retained_ends_with_whitespace,
                );
            }
            MarkerSpanClass::Loadable => {
                loadable_count += 1;
                loadable_spans.push((marker_start, end));
                if collect_refs {
                    let candidate = collapse_wrapped_marker(
                        content
                            .get(marker_start..end)
                            .expect("marker bounds are on UTF-8 boundaries"),
                    );
                    #[cfg(test)]
                    record_candidate_ownership(candidate.len());
                    refs.push(candidate.into_owned());
                }
            }
        }

        cursor = end + 1;
    }

    if cursor < content.len() {
        retain_marker_text(
            &mut cleaned,
            materialize,
            &mut text_bytes,
            &mut retained_ends_with_whitespace,
            content
                .get(cursor..)
                .expect("cursor is on a UTF-8 boundary"),
        );
    }

    ParsedImageMarkers {
        cleaned: if materialize {
            trim_string_in_place(cleaned)
        } else {
            String::new()
        },
        refs,
        loadable_count,
        rejected_count,
        text_bytes,
        loadable_spans,
    }
}

pub fn parse_image_markers(content: &str) -> (String, Vec<String>) {
    let parsed = parse_image_markers_inner(content, ParseMode::RewriteAndCollect);
    (parsed.cleaned, parsed.refs)
}

/// Byte count of the non-marker text and the number of loadable references,
/// computed by the same scanner as `parse_image_markers` without building
/// the cleaned string or copying references. This is the text-level
/// primitive: it sees a content string, not a message, so it must never be
/// pointed at a tool-result carrier, whose images are its declared
/// attachments rather than marker syntax in its body. Message-level callers
/// go through [`message_image_summary`], which dispatches on carrier shape
/// and falls back to this scan for ordinary text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageMarkerSummary {
    pub text_bytes: usize,
    pub image_refs: usize,
}

pub fn image_marker_summary(content: &str) -> ImageMarkerSummary {
    let parsed = parse_image_markers_inner(content, ParseMode::Scan);
    ImageMarkerSummary {
        text_bytes: parsed.text_bytes,
        image_refs: parsed.loadable_count,
    }
}

/// Byte count of the text a message contributes and the number of images it
/// contributes, following preparation. A tool-result carrier counts its
/// declared IMAGE attachments and is never body-scanned, so marker syntax
/// quoted in a carrier body is text, and a legacy carrier (nothing declared
/// at the fixed position) contributes no images at all. A carrier's
/// `text_bytes` is its retained body length: the envelope's `content` string
/// for a native carrier, and the carrier text with its image attachment
/// lines lifted (non-image lines retained) for a prompt carrier. That is
/// what a current-turn dispatch delivers; a stale carrier is priced as its
/// bytes by the estimator instead (see `ImageMarkerDisposition::Stripped`).
/// Every other message falls back to the text-level [`image_marker_summary`]
/// scan of its content.
pub fn message_image_summary(message: &ChatMessage) -> ImageMarkerSummary {
    if !message.attachments.is_empty() || message.tool_result.is_some() {
        return ImageMarkerSummary {
            text_bytes: message.content.len(),
            image_refs: message_image_count(message),
        };
    }
    let Some(parts) = classify(&message.role, &message.content) else {
        return image_marker_summary(&message.content);
    };
    if !parts.declared {
        // Legacy carrier, raw tool text included: the fixed position
        // declared nothing, so no image is promoted; the body is delivered
        // as text, markers included.
        return ImageMarkerSummary {
            text_bytes: parts.text.len(),
            image_refs: 0,
        };
    }
    let image_ref_count = image_refs(&parts).len();
    match parts.kind {
        CarrierKind::Native => ImageMarkerSummary {
            text_bytes: parts.text.len(),
            image_refs: image_ref_count,
        },
        CarrierKind::Prompt => {
            // The user arm's delivered text: image attachment lines lift out
            // as image parts, non-image lines stay, and the count header
            // re-renders with the retained attachments.
            let retained: Vec<AttachmentReference> = parts
                .attachments
                .iter()
                .filter(|marker| marker.kind != AttachmentKind::Image)
                .cloned()
                .collect();
            ImageMarkerSummary {
                text_bytes: render_prompt_tool_carrier(&parts.text, &retained).len(),
                image_refs: image_ref_count,
            }
        }
    }
}

/// Project non-image attachment references into temporary text for adapters
/// that do not have native file blocks. Canonical history remains structured;
/// this view exists only at the provider request boundary.
pub(crate) fn project_attachment_metadata(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    if !messages.iter().any(|message| {
        message
            .attachments
            .iter()
            .any(|attachment| attachment.kind != AttachmentKind::Image)
    }) {
        return Cow::Borrowed(messages);
    }

    let mut projected = messages.to_vec();
    for message in &mut projected {
        let descriptions: Vec<String> = message
            .attachments
            .iter()
            .filter(|attachment| attachment.kind != AttachmentKind::Image)
            .map(|attachment| {
                let kind = match attachment.kind {
                    AttachmentKind::Audio => "audio",
                    AttachmentKind::Video => "video",
                    AttachmentKind::Document => "document",
                    AttachmentKind::Image => "image",
                };
                if attachment.target.starts_with("data:") {
                    format!("Attached {kind}: inline data")
                } else {
                    format!("Attached {kind}: {}", attachment.target)
                }
            })
            .collect();
        if !descriptions.is_empty() {
            message.append_note(&descriptions.join("\n"));
            message
                .attachments
                .retain(|attachment| attachment.kind == AttachmentKind::Image);
        }
    }
    Cow::Owned(projected)
}

pub fn count_image_markers(messages: &[ChatMessage]) -> usize {
    let current_turn_tool_indices = current_turn_tool_result_indices(messages);
    count_image_markers_with_current_turn_tool_results(messages, &current_turn_tool_indices)
}

/// One non-owning pass over the messages the provider would normalize,
/// returning `(loadable, rejected)` marker counts.
///
/// Both counts feed the fast-path decision at the top of
/// [`prepare_messages_inner`], so they are collected together: two separate
/// counting rounds would double the parse work on every request for no
/// benefit. Per message the pair comes from
/// [`message_image_marker_counts`], the counting twin of
/// [`count_message_images`]: a carrier counts its declared attachments and
/// never parses its body, and only a non-carrier message reports the
/// scanner's rejected count for its text.
fn scan_image_marker_counts_with_current_turn_tool_results(
    messages: &[ChatMessage],
    current_turn_tool_result_indices: &HashSet<usize>,
) -> (usize, usize) {
    messages
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            should_normalize_message_images(*index, message, current_turn_tool_result_indices)
        })
        .map(|(_, message)| message_image_marker_counts(message))
        .fold(
            (0, 0),
            |(loadable, rejected), (more_loadable, more_rejected)| {
                (loadable + more_loadable, rejected + more_rejected)
            },
        )
}

fn count_image_markers_with_current_turn_tool_results(
    messages: &[ChatMessage],
    current_turn_tool_result_indices: &HashSet<usize>,
) -> usize {
    scan_image_marker_counts_with_current_turn_tool_results(
        messages,
        current_turn_tool_result_indices,
    )
    .0
}

pub fn contains_image_markers(messages: &[ChatMessage]) -> bool {
    count_image_markers(messages) > 0
}

pub fn count_user_image_markers(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .filter(|message| message.role == "user" && !is_tool_result_message(message))
        .map(message_image_count)
        .sum()
}

pub fn count_latest_user_image_markers(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .rev()
        .find(|message| message.role == "user" && !is_tool_result_message(message))
        .map(message_image_count)
        .unwrap_or(0)
}

/// Count image markers in the latest user message whose references would
/// actually resolve to an attachment: an inline `data:` URI that passes the
/// shared structural check, a remote `http(s)` URL when `remote_allowed` is
/// set (counted without any network access), or a local path that the
/// caller's `path_allowed` predicate accepts and that exists as a file.
/// Marker syntax alone does not count, so prose that merely looks
/// like a marker cannot fail a turn on a text-only model.
///
/// A local reference counts only when it is absolute AND `path_allowed`
/// accepts it. Relative references never count: this module has no agent
/// workspace of its own, and a bare existence check would resolve a relative
/// reference against the process working directory instead, which is not
/// where the runtime's file tools resolve relative paths, so there is no
/// answer this module could give that matches the loader. The predicate
/// exists because the ledger of who may read a path is the agent's
/// filesystem policy in the runtime, which this crate cannot depend on;
/// callers pass the same check their file tools apply, so "resolvable" means
/// exactly "the agent could read this file".
///
/// This touches at most the markers of the latest user message. The
/// classification pass over them is inline and I/O-free: a `data:`
/// reference needs only the shared structural check, a remote URL only
/// the `remote_allowed` flag, a relative reference never counts, and an
/// absolute reference only appends to a candidate list. For at most
/// [`MAX_RESOLVABILITY_CANDIDATES`] absolute candidates the caller's
/// `path_allowed` predicate and one `std::fs::metadata` existence
/// probe each run inside a single `tokio::task::spawn_blocking` task,
/// so no policy-resolution or filesystem work runs on the async
/// executor thread (a predicate may do arbitrary synchronous
/// filesystem work; the runtime's resolves symlinks). A path the
/// predicate rejects is never probed, and neither is a relative
/// reference, a data URI, or a remote URL. It does no network I/O and
/// no decoding.
///
/// The maximum number of absolute local-path markers in the latest user
/// message for which ANY work runs, policy resolution and the existence
/// probe alike: at most this many candidates reach the one
/// [`tokio::task::spawn_blocking`] task inside
/// [`count_latest_user_resolvable_image_markers`]. Absolute markers past
/// the bound count as resolvable with NO policy call and NO probe, so the
/// caller fails toward its loud capability error, never toward silently
/// degrading away a real attachment (over budget the count can only
/// grow). The bound sits BEFORE the policy check, so a message cannot buy
/// unbounded policy work with unbounded markers; this is a semantic
/// change from the earlier probe-budget shape, which still ran the policy
/// for overflow markers. The bound exists because no upstream limit bounds
/// the marker count of a single inbound user message (transport frame
/// caps operate at megabytes, not markers). `parse_image_markers` remains
/// the single source of truth for what a marker reference is, and
/// `split_base64_image_data_uri` for what a valid inline data URI is.
pub const MAX_RESOLVABILITY_CANDIDATES: usize = 16;

pub async fn count_latest_user_resolvable_image_markers(
    messages: &[ChatMessage],
    remote_allowed: bool,
    path_allowed: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
) -> usize {
    let Some(message) = messages
        .iter()
        .rev()
        .find(|message| message.role == "user" && !is_tool_result_message(message))
    else {
        return 0;
    };
    // Inline, I/O-free classification: `inline` counts references that
    // resolve without any policy or filesystem work; absolute local
    // paths become candidates for the one blocking task below.
    let mut inline = 0;
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut overflow = 0;
    for reference in message_image_references(message) {
        if reference.starts_with("data:") {
            if split_base64_image_data_uri(&reference, MAX_ENCODED_IMAGE_PAYLOAD_BYTES).is_ok() {
                inline += 1;
            }
        } else if reference.starts_with("http://") || reference.starts_with("https://") {
            if remote_allowed {
                inline += 1;
            }
        } else if !Path::new(&reference).is_absolute() {
            // Relative references never count: see the doc comment on
            // `count_latest_user_resolvable_image_markers`.
        } else if candidates.len() < MAX_RESOLVABILITY_CANDIDATES {
            candidates.push(PathBuf::from(reference));
        } else {
            // Over the candidate bound: no policy call, no probe, and
            // the marker counts as resolvable, so the caller fails
            // toward the loud capability error, never toward silently
            // stripping an attachment that may be real.
            overflow += 1;
        }
    }
    if candidates.is_empty() {
        return inline + overflow;
    }
    let candidate_count = candidates.len();
    // ONE blocking task per gate evaluation, not one per marker: the
    // predicate and the existence probe do synchronous filesystem work
    // and must stay off the async executor thread. The `Arc` signature
    // exists because `spawn_blocking` needs `'static`.
    let probe = tokio::task::spawn_blocking(move || {
        candidates
            .iter()
            .filter(|path| path_allowed(path) && std::fs::metadata(path).is_ok_and(|m| m.is_file()))
            .count()
    });
    // JoinError means the predicate panicked or the runtime is shutting
    // down: count every candidate as resolvable, the same
    // fail-toward-refusal rule as overflow. zeroclaw-providers has no
    // tracing dependency, so the failure is silent here.
    let probed = match probe.await {
        Ok(count) => count,
        Err(_join_error) => candidate_count,
    };
    inline + probed + overflow
}

/// Media-marker kinds this module recognizes. `IMAGE` is the only kind
/// resolved into provider content parts; [`AUDIO_MARKER_KINDS`] is the strict
/// subset degraded when a loadable payload would otherwise reach the model as
/// literal text. Both marker regexes below derive their kind alternation from
/// these consts so the strip-all and strip-audio paths cannot drift apart on
/// which kinds exist. The channel grammar (`ATTACHMENT_KINDS` in
/// `crates/zeroclaw-channels/src/util.rs`) recognizes these same kinds plus
/// `LOCATION`, which carries coordinates rather than a file reference and has
/// no provider-side handling; the two lists live in different crates
/// deliberately (providers cannot depend on channels).
const MEDIA_MARKER_KINDS: &[&str] = &[
    "IMAGE", "PHOTO", "DOCUMENT", "FILE", "VIDEO", "VOICE", "AUDIO",
];

/// Marker kinds whose loadable payload must not stay model-visible. No
/// provider resolves audio into content parts, and an audio path is not
/// otherwise actionable by the model: asked what it hears, a model handed a
/// bare path tends to fabricate having played the file. Every other kind in
/// [`MEDIA_MARKER_KINDS`] keeps its payload — `IMAGE` is resolved for vision
/// downstream, and `PHOTO`/`DOCUMENT`/`FILE`/`VIDEO` paths stay actionable
/// (file tools read them, and the channel delivery contract has the model
/// copy them into outbound reply markers), so stripping those would break
/// document and file delivery.
const AUDIO_MARKER_KINDS: &[&str] = &["VOICE", "AUDIO"];

/// Force-compile this module's lazy regexes on the caller's thread.
///
/// A cold `regex` compile descends through dozens of `regex_automata` NFA
/// compiler frames; `strip_media_markers` and the audio-marker checks run
/// deep inside turn processing, so the registry builder warms both here —
/// on its own dedicated thread — before any turn stack exists.
pub fn warm_lazy_regexes() {
    // Force the fn-local media-marker regex by running one strip; the
    // result is unused, only the initialization matters.
    let _ = strip_media_markers("");
    std::sync::LazyLock::force(&AUDIO_MARKER_RE);
}

/// Text a degraded media marker is replaced with before the history reaches
/// a model that cannot consume the payload. The model may echo it verbatim
/// into a reply, so it is plain prose rather than bracket syntax: it must
/// never parse as an outbound delivery marker (`[KIND:target]`, which the
/// channel parsers key on `[` and `:`), and it contains no JSON-special
/// characters so a marker replaced inside a native tool-result blob leaves
/// the surrounding object valid.
pub const MEDIA_PLACEHOLDER: &str = "(media attachment omitted)";

/// Degrade one message for a text-only route: a tool-result carrier loses
/// exactly its declared attachments and keeps its body verbatim (legacy
/// carriers included — a marker in tool body text is text, and rewriting it
/// is the incident this contract exists to prevent); every other message has
/// its media markers replaced with the placeholder as before, through the
/// model-visible rewrite so signed envelope fields replay byte-for-byte.
pub fn strip_message_media(message: &ChatMessage) -> ChatMessage {
    if !message.attachments.is_empty() || message.tool_result.is_some() {
        return ChatMessage {
            attachments: Vec::new(),
            ..message.clone()
        };
    }
    if let Some(parts) = classify(&message.role, &message.content) {
        if parts.declared {
            let emptied: Vec<AttachmentReference> = Vec::new();
            return ChatMessage {
                content: rebuild_carrier(&message.role, &message.content, &parts, &emptied),
                ..message.clone()
            };
        }
        // Legacy carrier: the body is text; nothing to degrade.
        return message.clone();
    }
    ChatMessage {
        content: strip_media_markers_model_visible(message),
        ..message.clone()
    }
}

pub fn strip_media_markers(text: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(&format!(
            r"(?i)\[(?:{}):[^\]]*\]",
            MEDIA_MARKER_KINDS.join("|")
        ))
        .expect("static media-marker regex must compile")
    });
    RE.replace_all(text, MEDIA_PLACEHOLDER).into_owned()
}

/// Matches the audio-kind markers ([`AUDIO_MARKER_KINDS`]), capturing the
/// payload for the loadable-reference check.
static AUDIO_MARKER_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(&format!(
        r"(?i)\[(?:{}):([^\]]*)\]",
        AUDIO_MARKER_KINDS.join("|")
    ))
    .expect("static audio-marker regex must compile")
});

/// Replace audio markers (`[AUDIO:...]`, `[VOICE:...]`) whose payload is a
/// *loadable* reference (absolute path, `http(s)://` URL, or `data:` URI) with
/// the same [`MEDIA_PLACEHOLDER`] the degrade path uses, returning the
/// rewritten text and the number of markers replaced.
///
/// Non-loadable payloads are left as literal text — placeholders (`[AUDIO:...]`),
/// prose (`[AUDIO:<clip>]`), and the no-transcription note (`[Audio: attached]`)
/// are harmless and must survive — mirroring how [`parse_image_markers`]
/// preserves non-loadable `[IMAGE:...]` markers. Runs over the raw string so it
/// also cleans a marker embedded in a native tool-result JSON blob
/// (`{"content":"…[AUDIO:/clip.wav]…"}`); see [`MEDIA_PLACEHOLDER`] for why
/// the surrounding object stays valid.
fn strip_unplayable_audio_markers(text: &str) -> (String, usize) {
    let mut stripped = 0usize;
    let out = AUDIO_MARKER_RE.replace_all(text, |caps: &regex::Captures<'_>| {
        let payload = collapse_wrapped_marker(&caps[1]);
        if !payload.is_empty() && is_loadable_image_reference(&payload) {
            stripped += 1;
            MEDIA_PLACEHOLDER.to_string()
        } else {
            // Preserve placeholder/prose markers verbatim.
            caps[0].to_string()
        }
    });
    (out.into_owned(), stripped)
}

/// Apply `rewrite` to the model-visible text of one history message.
///
/// An assistant message in native tool-call history is the JSON envelope
/// built by the runtime (`{"content": …, "tool_calls": […],
/// "reasoning_content"?: …}`) and parsed back by the provider adapters.
/// It counts as an envelope only when its `tool_calls` value deserializes
/// as `Vec<ToolCall>` — the same predicate every provider adapter uses to
/// decide that an assistant message is a tool-call envelope — so a blob
/// the adapters would replay as plain text (absent, null, non-array, or
/// malformed call list) is sanitized as plain text, failing closed to the
/// whole-string rewrite instead of being protected field-wise.
///
/// Only its `content` string is rewritten: `reasoning_content` carries
/// signed thinking blocks that must replay byte-for-byte, and
/// `tool_calls[].extra_content` carries provider signatures. The envelope
/// is re-serialized only when `content` actually changed, so an untouched
/// envelope stays byte-identical. Every other message is rewritten as a
/// whole string, which keeps a marker inside a native tool-result blob
/// cleaned in place (see [`MEDIA_PLACEHOLDER`]).
///
/// The protected shape is the intersection every adapter treats as an
/// envelope. The compatible adapter alone also recognizes a
/// reasoning-without-calls envelope, but the Anthropic and OpenAI-family
/// adapters would replay that blob as plain text, so protecting it here
/// would leak its markers exactly the way a malformed call list does; it
/// stays under the whole-string rule — a shape the current runtime writer
/// never produces, since it stores plain text and drops reasoning when
/// there are no calls.
fn rewrite_model_visible_text(
    message: &ChatMessage,
    rewrite: impl Fn(&str) -> (String, usize),
) -> (String, usize) {
    let parsed_envelope = if message.role == "assistant" {
        serde_json::from_str::<serde_json::Value>(&message.content).ok()
    } else {
        None
    };
    let Some(mut envelope) = parsed_envelope else {
        return rewrite(&message.content);
    };
    if !envelope.get("tool_calls").is_some_and(|tool_calls| {
        serde_json::from_value::<Vec<zeroclaw_api::model_provider::ToolCall>>(tool_calls.clone())
            .is_ok()
    }) {
        return rewrite(&message.content);
    }
    let Some(content) = envelope.get("content").and_then(serde_json::Value::as_str) else {
        // A null or absent `content` carries nothing model-visible to
        // rewrite; the envelope must stay byte-identical.
        return (message.content.clone(), 0);
    };
    let (rewritten, n) = rewrite(content);
    if n == 0 {
        // Nothing changed: hand back the original bytes, never a
        // re-serialization whose key order or escaping could drift.
        return (message.content.clone(), 0);
    }
    envelope["content"] = serde_json::Value::String(rewritten);
    (envelope.to_string(), n)
}

/// Strip every media marker from the model-visible text of one message,
/// for the text-only degrade path: all marker kinds, all roles.
///
/// Same contract as [`sanitize_image_markers`] and
/// [`sanitize_audio_markers`], applied to a single message: an assistant
/// tool-call envelope is rewritten field-wise (only its `content` string,
/// through `rewrite_model_visible_text`) so signed `reasoning_content` and
/// `tool_calls[].extra_content` replay byte-for-byte, and every other
/// message is rewritten as a whole string. [`strip_media_markers`] stays
/// the plain-string form for callers that hold text rather than a history
/// message.
pub fn strip_media_markers_model_visible(message: &ChatMessage) -> String {
    rewrite_model_visible_text(message, |text| {
        let out = strip_media_markers(text);
        let n = usize::from(out != text);
        (out, n)
    })
    .0
}

/// Strip loadable audio markers (see `strip_unplayable_audio_markers`)
/// across every message in `messages`, logging one degradation warning when
/// any are removed. Returns the input borrowed when no candidate marker is
/// present (the common, allocation-free path) or an owned rebuilt vector
/// otherwise.
///
/// Assistant messages in native tool-call history are rewritten field-wise —
/// only their `content` string, through `rewrite_model_visible_text` — so
/// signed reasoning inside the envelope survives the seam.
///
/// This is the shared seam keeping a raw audio path out of provider payloads,
/// whichever route the history takes:
/// - the main iteration prep ([`prepare_messages_for_provider`], via
///   `prepare_messages_inner`), and
/// - one-shot queries that dispatch history directly without full prep (the
///   max-iteration graceful summary and the other `run_model_query` callers).
///
/// Non-audio media markers pass through untouched; see `AUDIO_MARKER_KINDS`
/// for why the split falls where it does.
///
/// A DECLARED carrier never has its text regex-stripped: its audio
/// attachments drop from the declared list (the count the strict parser
/// checks stays consistent, so a mixed declaration cannot degrade to legacy
/// and lose its images), and its body is verbatim. A LEGACY carrier is
/// cloned unchanged — its body is text and no seam rewrites it. Ordinary
/// messages keep the regex strip.
pub fn sanitize_audio_markers(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    // The gate fires only for messages the pass below can change: an
    // ordinary message carrying audio marker syntax, or a declared carrier
    // whose attachment list names an audio kind. A legacy carrier is cloned
    // unchanged, so it never fires the pass.
    if !messages.iter().any(|m| {
        if !m.attachments.is_empty() || m.tool_result.is_some() {
            return m
                .attachments
                .iter()
                .any(|attachment| attachment.kind == AttachmentKind::Audio);
        }
        match classify(&m.role, &m.content) {
            Some(parts) => {
                parts.declared
                    && parts
                        .attachments
                        .iter()
                        .any(|marker| marker.kind == AttachmentKind::Audio)
            }
            None => AUDIO_MARKER_RE.is_match(&m.content),
        }
    }) {
        return Cow::Borrowed(messages);
    }

    let mut stripped = 0usize;
    let rebuilt: Vec<ChatMessage> = messages
        .iter()
        .map(|m| {
            if !m.attachments.is_empty() || m.tool_result.is_some() {
                let retained: Vec<AttachmentReference> = m
                    .attachments
                    .iter()
                    .filter(|attachment| attachment.kind != AttachmentKind::Audio)
                    .cloned()
                    .collect();
                if retained.len() != m.attachments.len() {
                    stripped += m.attachments.len() - retained.len();
                    return ChatMessage {
                        attachments: retained,
                        ..m.clone()
                    };
                }
                return m.clone();
            }
            // A declared carrier handles audio as metadata. Its marker lines
            // are the declaration the strict parser counts: rewriting one
            // with the regex broke the count, degraded the whole carrier to
            // legacy, and lost every attachment it declared — image included.
            // Audio attachments drop from the declared list instead; the
            // body is never touched, so a body quoting audio syntax stays
            // verbatim under the attachment-identity contract.
            if let Some(parts) = classify(&m.role, &m.content) {
                if !parts.declared {
                    // A legacy carrier is delivered as its bytes: nothing
                    // declared, nothing promoted, and no seam rewrites its
                    // body.
                    return m.clone();
                }
                let retained: Vec<AttachmentReference> = parts
                    .attachments
                    .iter()
                    .filter(|marker| marker.kind != AttachmentKind::Audio)
                    .cloned()
                    .collect();
                if retained.len() != parts.attachments.len() {
                    stripped += parts.attachments.len() - retained.len();
                    return ChatMessage {
                        content: rebuild_carrier(&m.role, &m.content, &parts, &retained),
                        ..m.clone()
                    };
                }
                return m.clone();
            }
            let (content, n) = rewrite_model_visible_text(m, strip_unplayable_audio_markers);
            stripped += n;
            ChatMessage {
                content,
                ..m.clone()
            }
        })
        .collect();

    if stripped > 0 {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "markers_stripped": stripped,
                })),
            "multimodal: stripped unplayable audio marker(s) (AUDIO/VOICE); no provider resolves audio into content parts, so a raw path/URL was replaced with a placeholder (or dropped from a declared carrier's attachment list) instead of being sent to the model as text"
        );
    }

    Cow::Owned(rebuilt)
}

/// Matches image markers, capturing the payload for the inline-reference
/// check. Built from [`IMAGE_MARKER_PREFIX`] so this seam helper and
/// [`parse_image_markers`] agree on exactly which markers are image markers;
/// the match is case-sensitive for the same reason.
static IMAGE_MARKER_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(&format!(
        r"{}([^\]]*)\]",
        regex::escape(IMAGE_MARKER_PREFIX)
    ))
    .expect("static image-marker regex must compile")
});

/// Replace image markers whose payload is a loadable reference other than an
/// inline `data:` URI (a filesystem path or an `http(s)://` URL) with the same
/// [`MEDIA_PLACEHOLDER`] the degrade path uses, returning the rewritten text
/// and the number of markers replaced.
///
/// A `data:` URI is inline content: it has either already passed the
/// normalizer's size and MIME checks or will hit the provider adapter's
/// structural check, so it stays. Non-loadable payloads are prose and stay
/// verbatim, mirroring how [`parse_image_markers`] preserves them. Runs over
/// the raw string so a marker embedded in a native tool-result JSON blob is
/// cleaned in place; see [`MEDIA_PLACEHOLDER`] for why the surrounding object
/// stays valid.
/// An image reference the one-shot dispatch seams cannot deliver: a loadable
/// filesystem path or `http(s)://` URL, as opposed to inline `data:` content
/// or non-loadable prose. One definition shared by the legacy body sweep and
/// the declared-attachment drop below so the two paths cannot drift apart on
/// what counts as undeliverable.
fn is_undeliverable_image_reference(payload: &str) -> bool {
    !payload.is_empty() && is_loadable_image_reference(payload) && !payload.starts_with("data:")
}

fn strip_undeliverable_image_markers(text: &str) -> (String, usize) {
    let mut stripped = 0usize;
    let out = IMAGE_MARKER_RE.replace_all(text, |caps: &regex::Captures<'_>| {
        let payload = collapse_wrapped_marker(&caps[1]);
        if is_undeliverable_image_reference(&payload) {
            stripped += 1;
            MEDIA_PLACEHOLDER.to_string()
        } else {
            // Preserve inline data URIs and non-loadable markers verbatim.
            caps[0].to_string()
        }
    });
    (out.into_owned(), stripped)
}

/// Strip image markers that cannot be delivered inline (see
/// `strip_undeliverable_image_markers`) across every message, logging one
/// degradation warning when any are removed. Returns the input borrowed when
/// no message needs the seam (the common, allocation-free path) or an owned
/// rebuilt vector otherwise.
///
/// Assistant messages in native tool-call history are rewritten field-wise —
/// only their `content` string, through `rewrite_model_visible_text` — so
/// signed reasoning inside the envelope survives the seam.
///
/// This is the fail-closed backstop on one-shot dispatch seams that send
/// stored history without the full multimodal preparation: a filesystem path
/// or URL image reference can no longer reach a provider adapter, whichever
/// route the history took. Inline `data:` URIs and non-loadable prose markers
/// pass through; callers that want the turn's images delivered run the full
/// normalizer before they reach this point.
///
/// A DECLARED carrier is never body-scanned here: its image attachments that
/// name a path or URL (not an inline `data:` URI) drop from the declared
/// list, and its body stays verbatim, so marker syntax a tool quoted in its
/// output remains text under the attachment-identity contract. A LEGACY
/// carrier is cloned unchanged: it declared nothing, its body is text, and
/// this seam does not rewrite it. Ordinary messages keep the regex strip.
pub fn sanitize_image_markers(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    // The gate fires only for messages the pass below can change: an
    // ordinary message carrying marker syntax, or a declared carrier whose
    // attachment list names an image this seam cannot deliver. A legacy
    // carrier is cloned unchanged, so it never fires the pass.
    if !messages.iter().any(|m| {
        if !m.attachments.is_empty() || m.tool_result.is_some() {
            return m.attachments.iter().any(|attachment| {
                attachment.kind == AttachmentKind::Image
                    && is_undeliverable_image_reference(&attachment.target)
            });
        }
        match classify(&m.role, &m.content) {
            Some(parts) => {
                parts.declared
                    && parts.attachments.iter().any(|marker| {
                        marker.kind == AttachmentKind::Image
                            && is_undeliverable_image_reference(&collapse_wrapped_marker(
                                &marker.target,
                            ))
                    })
            }
            None => IMAGE_MARKER_RE.is_match(&m.content),
        }
    }) {
        return Cow::Borrowed(messages);
    }

    let mut stripped = 0usize;
    let rebuilt: Vec<ChatMessage> = messages
        .iter()
        .map(|m| {
            if !m.attachments.is_empty() || m.tool_result.is_some() {
                let attachments: Vec<_> = m
                    .attachments
                    .iter()
                    .filter(|attachment| {
                        attachment.kind != AttachmentKind::Image
                            || !is_undeliverable_image_reference(&attachment.target)
                    })
                    .cloned()
                    .collect();
                stripped += m.attachments.len() - attachments.len();
                return ChatMessage {
                    attachments,
                    ..m.clone()
                };
            }
            // A declared carrier handles images as metadata, mirroring
            // `sanitize_audio_markers`: its marker lines are the declaration
            // the strict parser counts, so sweeping the body with the regex
            // would rewrite marker syntax a tool quoted as text. Path/URL
            // image attachments drop from the declared list instead (the
            // count the parser checks stays consistent); the body is never
            // touched.
            if let Some(parts) = classify(&m.role, &m.content) {
                if !parts.declared {
                    // A legacy carrier is delivered as its bytes: nothing
                    // declared, nothing promoted, and no seam rewrites its
                    // body.
                    return m.clone();
                }
                let retained: Vec<AttachmentReference> = parts
                    .attachments
                    .iter()
                    .filter(|marker| {
                        marker.kind != AttachmentKind::Image
                            || !is_undeliverable_image_reference(&collapse_wrapped_marker(
                                &marker.target,
                            ))
                    })
                    .cloned()
                    .collect();
                if retained.len() != parts.attachments.len() {
                    stripped += parts.attachments.len() - retained.len();
                    return ChatMessage {
                        content: rebuild_carrier(&m.role, &m.content, &parts, &retained),
                        ..m.clone()
                    };
                }
                return m.clone();
            }
            // Only messages `classify` does not treat as carriers at all
            // reach the historical body sweep: every carrier shape, legacy
            // included, returns above with its body untouched, so the sweep
            // sees ordinary message text only.
            let (content, n) = rewrite_model_visible_text(m, strip_undeliverable_image_markers);
            stripped += n;
            ChatMessage {
                content,
                ..m.clone()
            }
        })
        .collect();

    if stripped > 0 {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "markers_stripped": stripped,
                })),
            "multimodal: stripped image marker(s) with a path or URL reference on a one-shot dispatch seam; no size or content validation runs there, so the reference was replaced with a placeholder (or dropped from a declared carrier's attachment list) instead of being sent to the model as text"
        );
    }

    Cow::Owned(rebuilt)
}

pub fn extract_ollama_image_payload(image_ref: &str) -> Option<String> {
    if image_ref.starts_with("data:") {
        let comma_idx = image_ref.find(',')?;
        let (_, payload) = image_ref.split_at(comma_idx + 1);
        let payload = payload.trim();
        if payload.is_empty() {
            None
        } else {
            Some(payload.to_string())
        }
    } else {
        Some(image_ref.trim().to_string()).filter(|value| !value.is_empty())
    }
}

/// Count the images a message contributes to the outbound request: a carrier
/// counts its declared image attachments (its body is never scanned); a user
/// message counts its text markers; everything else counts zero.
fn count_message_images(message: &ChatMessage) -> usize {
    message_image_marker_counts(message).0
}

/// A structured tool result is a first-class media carrier. The serialized
/// carrier check remains only for old histories and migration fixtures.
fn is_tool_result_message(message: &ChatMessage) -> bool {
    if message.tool_result.is_some() {
        return true;
    }
    if !message.attachments.is_empty() {
        return message.role == "tool";
    }
    is_tool_result_carrier(&message.role, &message.content)
}

/// Return the image references owned by a message without interpreting its
/// visible body. Explicit attachments are authoritative; carrier parsing is
/// the compatibility path for pre-typed histories.
fn message_image_references(message: &ChatMessage) -> Vec<String> {
    if !message.attachments.is_empty() || message.tool_result.is_some() {
        return message
            .attachments
            .iter()
            .filter(|attachment| attachment.kind == AttachmentKind::Image)
            .map(|attachment| attachment.target.clone())
            .collect();
    }
    if let Some(parts) = classify(&message.role, &message.content) {
        return if parts.declared {
            image_refs(&parts)
        } else {
            Vec::new()
        };
    }
    // Ordinary untyped user messages are the only compatibility path that
    // still scans body markers. Tool-result bodies are deliberately excluded.
    if message.role == "user" {
        parse_image_markers(&message.content).1
    } else {
        Vec::new()
    }
}

fn message_image_count(message: &ChatMessage) -> usize {
    if !message.attachments.is_empty() || message.tool_result.is_some() {
        return message
            .attachments
            .iter()
            .filter(|attachment| attachment.kind == AttachmentKind::Image)
            .count();
    }
    if is_tool_result_message(message) {
        return message_image_references(message).len();
    }
    parse_image_markers_inner(&message.content, ParseMode::Scan).loadable_count
}

/// The `(images, rejected-markers)` pair a message contributes to the counts
/// [`scan_image_marker_counts_with_current_turn_tool_results`] collects:
/// the counting twin of [`count_message_images`]. A carrier counts its
/// declared image attachments (a legacy carrier declares none, so it counts
/// nothing) and never parses its body, so a marker in a carrier body is text
/// under the attachment-identity contract and contributes to neither count.
/// A user message reports the scanner's pair for its text, over-ceiling
/// markers included (`ParseMode::Scan` owns no candidate bodies); every
/// other message counts zero.
fn message_image_marker_counts(message: &ChatMessage) -> (usize, usize) {
    if !message.attachments.is_empty() || message.tool_result.is_some() {
        return (message_image_count(message), 0);
    }
    if let Some(parts) = classify(&message.role, &message.content) {
        return (image_refs(&parts).len(), 0);
    }
    if message.role == "user" {
        let parsed = parse_image_markers_inner(&message.content, ParseMode::Scan);
        return (parsed.loadable_count, parsed.rejected_count);
    }
    (0, 0)
}

/// Split user-role content for image lifting: a prompt-mode tool carrier
/// contributes only its declared image attachment lines (the body is never
/// scanned, and non-image attachment lines stay in the text); every other
/// user message lifts text markers exactly as before.
///
/// Provider adapters that resolve user content into image parts call this
/// instead of `parse_image_markers` so a carrier body containing literal
/// marker syntax cannot smuggle an unintended image into the request.
pub fn parse_user_message_image_refs(content: &str) -> (String, Vec<String>) {
    if let Some(parts) = classify("user", content) {
        // A carrier is never body-scanned: a declared carrier contributes
        // its image attachment lines (non-image lines stay in the text), and
        // a legacy carrier contributes nothing at all — its body is text
        // under the attachment-identity contract.
        if !parts.declared {
            return (content.to_string(), Vec::new());
        }
        let mut refs = Vec::new();
        let mut retained = Vec::new();
        for marker in &parts.attachments {
            if marker.kind == AttachmentKind::Image {
                refs.push(marker.target.clone());
            } else {
                retained.push(marker.clone());
            }
        }
        let text = render_prompt_tool_carrier(&parts.text, &retained);
        return (text, refs);
    }
    parse_image_markers(content)
}

/// Typed counterpart used by provider adapters that still need to split a
/// user message into text and image parts. It never scans the body when the
/// message already carries explicit attachments; the string helper above is
/// retained for legacy serialized histories only.
pub fn parse_user_message(message: &ChatMessage) -> (String, Vec<String>) {
    if !message.attachments.is_empty() || message.tool_result.is_some() {
        return (
            message.content.clone(),
            message
                .attachments
                .iter()
                .filter(|attachment| attachment.kind == AttachmentKind::Image)
                .map(|attachment| attachment.target.clone())
                .collect(),
        );
    }
    parse_user_message_image_refs(&message.content)
}

/// Emit one warning per request when a legacy-shaped carrier body carries
/// image marker syntax. Under the attachment-identity contract those markers
/// are text and are never promoted, so third-party or pre-upgrade tools that
/// still emit them become visible instead of silently losing their images.
/// No marker text is logged.
fn warn_on_legacy_carrier_markers(messages: &[ChatMessage]) {
    let mut native_carriers = 0usize;
    let mut prompt_carriers = 0usize;
    let mut marker_count = 0usize;
    for message in messages {
        // `classify` folds raw tool text into the legacy native shape, so
        // every carrier — declared, legacy envelope, or raw text — is
        // counted through the same open.
        let Some(parts) = classify(&message.role, &message.content) else {
            continue;
        };
        if parts.declared || !parts.text.contains(IMAGE_MARKER_PREFIX) {
            continue;
        }
        match parts.kind {
            CarrierKind::Native => native_carriers += 1,
            CarrierKind::Prompt => prompt_carriers += 1,
        }
        marker_count += parse_image_markers(&parts.text).1.len();
    }
    if marker_count == 0 {
        return;
    }
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_category(::zeroclaw_log::EventCategory::Provider)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({
                "native_carriers": native_carriers,
                "prompt_carriers": prompt_carriers,
                "image_marker_count": marker_count,
            })),
        "legacy tool-result carrier body contains image marker syntax; treated as text, not attachments"
    );
}

/// Indices of every tool-result carrier in the CURRENT user turn: the
/// carriers after the most recent user message that is not itself a
/// prompt-mode tool-result carrier. If no such user message exists, every
/// tool-result carrier qualifies. Tool images stay live for the user turn
/// that produced them; they are stripped once the next user message
/// arrives, so a tool image is never replayed on every later request
/// forever.
pub(crate) fn current_turn_tool_result_indices(messages: &[ChatMessage]) -> HashSet<usize> {
    let current_turn_start = messages
        .iter()
        .rposition(|message| message.role == "user" && !is_tool_result_message(message));

    let mut indices = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        if current_turn_start.is_some_and(|start| index < start) {
            continue;
        }
        if is_tool_result_message(message) {
            indices.insert(index);
        }
    }
    indices
}

fn should_normalize_message_images(
    index: usize,
    message: &ChatMessage,
    current_turn_tool_result_indices: &HashSet<usize>,
) -> bool {
    if is_tool_result_message(message) {
        return current_turn_tool_result_indices.contains(&index);
    }

    message.role == "user"
}

/// How multimodal preparation will treat the `[IMAGE:...]` markers in a
/// message at its position in the history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageMarkerDisposition {
    /// Loadable markers become provider image blocks: user messages and the
    /// tool-result carriers in the current user turn. A carrier contributes
    /// its declared attachments; a legacy carrier contributes none.
    Normalized,
    /// Markers are stripped before dispatch: tool-result carriers before the
    /// current user turn.
    Stripped,
    /// Content is dispatched verbatim as text: system and assistant messages.
    Literal,
}

/// One disposition per message, computed with the same predicates preparation
/// uses (`is_tool_result_carrier`, `current_turn_tool_result_indices`,
/// `should_normalize_message_images`). Dispositions do not model the
/// config-dependent image limits (`max_images`, `max_image_turns`), which can
/// strip or cap images preparation would otherwise dispatch.
pub fn image_marker_dispositions(messages: &[ChatMessage]) -> Vec<ImageMarkerDisposition> {
    let current_turn_indices = current_turn_tool_result_indices(messages);
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if should_normalize_message_images(index, message, &current_turn_indices) {
                ImageMarkerDisposition::Normalized
            } else if is_tool_result_message(message) {
                ImageMarkerDisposition::Stripped
            } else {
                ImageMarkerDisposition::Literal
            }
        })
        .collect()
}

/// Compatibility name for the structured attachment accounting API used by
/// the kernel. The value is still computed from typed attachments; legacy
/// marker parsing remains confined to the provider boundary.
pub type AttachmentDisposition = ImageMarkerDisposition;

pub fn attachment_dispositions(messages: &[ChatMessage]) -> Vec<AttachmentDisposition> {
    image_marker_dispositions(messages)
}

pub fn count_image_attachments(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .zip(attachment_dispositions(messages))
        .filter(|(_, disposition)| *disposition == AttachmentDisposition::Normalized)
        .map(|(message, _)| message_image_count(message))
        .sum()
}

pub fn count_latest_user_image_attachments(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .rev()
        .find(|message| message.role == "user" && !is_tool_result_message(message))
        .map(message_image_count)
        .unwrap_or(0)
}

pub async fn count_latest_user_resolvable_image_attachments(
    messages: &[ChatMessage],
    remote_allowed: bool,
    path_allowed: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
) -> usize {
    let Some(message) = messages
        .iter()
        .rev()
        .find(|message| message.role == "user" && !is_tool_result_message(message))
    else {
        return 0;
    };
    let mut inline = 0;
    let mut candidates = Vec::new();
    let mut overflow = 0;
    for reference in message_image_references(message) {
        if reference.starts_with("data:") {
            if split_base64_image_data_uri(&reference, MAX_ENCODED_IMAGE_PAYLOAD_BYTES).is_ok() {
                inline += 1;
            }
        } else if reference.starts_with("http://") || reference.starts_with("https://") {
            if remote_allowed {
                inline += 1;
            }
        } else if !Path::new(&reference).is_absolute() {
            // Relative paths are not resolvable without a workspace policy.
        } else if candidates.len() < MAX_RESOLVABILITY_CANDIDATES {
            candidates.push(PathBuf::from(reference));
        } else {
            overflow += 1;
        }
    }
    if candidates.is_empty() {
        return inline + overflow;
    }
    let candidate_count = candidates.len();
    let probe = tokio::task::spawn_blocking(move || {
        candidates
            .iter()
            .filter(|path| path_allowed(path) && std::fs::metadata(path).is_ok_and(|m| m.is_file()))
            .count()
    });
    let probed = match probe.await {
        Ok(count) => count,
        Err(_) => candidate_count,
    };
    inline + probed + overflow
}

pub fn omit_image_attachments(message: &ChatMessage) -> ChatMessage {
    let mut result = message.clone();
    let original_count = result.attachments.len();
    result
        .attachments
        .retain(|attachment| attachment.kind != AttachmentKind::Image);
    if result.attachments.len() != original_count {
        result.append_note(MEDIA_PLACEHOLDER);
    }
    result
}

fn strip_tool_result_image_markers(message: &ChatMessage) -> ChatMessage {
    // A declared carrier empties its attachment list at the fixed position;
    // the body was never scanned, so it stays verbatim. Every other carrier
    // is legacy and is delivered as its bytes: nothing is stripped from it.
    // (Non-carriers never reach this helper; the replay path calls it only
    // for carriers.)
    let Some(parts) = classify(&message.role, &message.content).filter(|parts| parts.declared)
    else {
        return message.clone();
    };
    let emptied: Vec<AttachmentReference> = Vec::new();
    ChatMessage {
        content: rebuild_carrier(&message.role, &message.content, &parts, &emptied),
        ..message.clone()
    }
}

fn replay_message_without_stale_tool_images(
    index: usize,
    message: &ChatMessage,
    current_turn_tool_result_indices: &HashSet<usize>,
) -> ChatMessage {
    if is_tool_result_message(message) && !current_turn_tool_result_indices.contains(&index) {
        if !message.attachments.is_empty() || message.tool_result.is_some() {
            return ChatMessage {
                attachments: message
                    .attachments
                    .iter()
                    .filter(|attachment| attachment.kind != AttachmentKind::Image)
                    .cloned()
                    .collect(),
                ..message.clone()
            };
        }
        strip_tool_result_image_markers(message)
    } else {
        message.clone()
    }
}

/// Normalize a declared carrier's image attachments into data URIs at the
/// fixed position, keeping the body verbatim (a load-failure note is the only
/// text ever appended).
///
/// `None` when the message is not a carrier that declared image attachments:
/// legacy carriers and text-only carriers pass through untouched, because
/// their bodies are text under the attachment-identity contract and are never
/// scanned.
async fn normalize_carrier_attachments(
    message: &ChatMessage,
    config: &MultimodalConfig,
    max_bytes: usize,
    nat64_prefixes: &[String],
    ctx: &ImageNormalizeCtx<'_>,
    cache: Option<&mut LocalImageCache>,
    remaining_budget: &mut u64,
) -> Option<(ChatMessage, bool)> {
    if message.tool_result.is_some() {
        return None;
    }
    let parts = classify(&message.role, &message.content)?;
    if !parts.declared {
        return None;
    }
    let refs = image_refs(&parts);
    if refs.is_empty() {
        return None;
    }

    let normalized = normalize_image_references(
        &refs,
        config,
        max_bytes,
        nat64_prefixes,
        ctx,
        cache,
        remaining_budget,
    )
    .await;
    // Non-image attachments carry through untouched; image entries become the
    // successfully normalized URIs (in declaration order). Entries that could
    // not be loaded drop out of the list and are reported in the body note.
    let mut rebuilt: Vec<AttachmentReference> = parts
        .attachments
        .iter()
        .filter(|marker| marker.kind != AttachmentKind::Image)
        .cloned()
        .collect();
    rebuilt.extend(normalized.data_uris.iter().map(|uri| AttachmentReference {
        target: uri.clone(),
        kind: AttachmentKind::Image,
    }));
    let text = if normalized.skipped_count > 0 {
        append_skipped_image_note(&parts.text, normalized.skipped_count, refs.len())
    } else {
        parts.text.clone()
    };
    let rebuilt_parts = CarrierParts {
        text,
        attachments: rebuilt,
        declared: true,
        kind: parts.kind,
    };
    Some((
        ChatMessage {
            content: rebuild_carrier(
                &message.role,
                &message.content,
                &rebuilt_parts,
                &rebuilt_parts.attachments,
            ),
            ..message.clone()
        },
        !normalized.data_uris.is_empty(),
    ))
}

async fn normalize_structured_attachments(
    message: &ChatMessage,
    config: &MultimodalConfig,
    max_bytes: usize,
    nat64_prefixes: &[String],
    ctx: &ImageNormalizeCtx<'_>,
    cache: Option<&mut LocalImageCache>,
    remaining_budget: &mut u64,
) -> ChatMessage {
    let refs: Vec<String> = message_image_references(message);
    if refs.is_empty() {
        return message.clone();
    }
    let normalized = normalize_image_references(
        &refs,
        config,
        max_bytes,
        nat64_prefixes,
        ctx,
        cache,
        remaining_budget,
    )
    .await;
    let mut attachments: Vec<AttachmentReference> = message
        .attachments
        .iter()
        .filter(|attachment| attachment.kind != AttachmentKind::Image)
        .cloned()
        .collect();
    attachments.extend(
        normalized
            .data_uris
            .into_iter()
            .map(|target| AttachmentReference {
                target,
                kind: AttachmentKind::Image,
            }),
    );
    let content = if normalized.skipped_count > 0 {
        append_skipped_image_note(&message.content, normalized.skipped_count, refs.len())
    } else {
        message.content.clone()
    };
    ChatMessage {
        content,
        attachments,
        ..message.clone()
    }
}

/// Borrow the image limits and the installation's outbound address policy
/// together for one preparation pass, including cached and retry paths.
#[derive(Clone, Copy)]
pub struct ImagePreparationPolicy<'a> {
    config: &'a MultimodalConfig,
    nat64_prefixes: &'a [String],
}

impl<'a> ImagePreparationPolicy<'a> {
    pub fn new(config: &'a MultimodalConfig, nat64_prefixes: &'a [String]) -> Self {
        Self {
            config,
            nat64_prefixes,
        }
    }

    pub fn for_turn(
        config: &'a MultimodalConfig,
        root: Option<&'a zeroclaw_config::schema::Config>,
    ) -> Self {
        Self::new(
            config,
            root.map_or(&[], |root| root.security.nat64_prefixes.as_slice()),
        )
    }
}

// Standalone library callers have no installation-level network configuration.
impl<'a> From<&'a MultimodalConfig> for ImagePreparationPolicy<'a> {
    fn from(config: &'a MultimodalConfig) -> Self {
        Self::new(config, &[])
    }
}

pub async fn prepare_messages_for_provider<'a>(
    messages: &[ChatMessage],
    config: impl Into<ImagePreparationPolicy<'a>>,
) -> anyhow::Result<PreparedMessages> {
    prepare_messages_inner(messages, config.into(), None).await
}

/// Like [`prepare_messages_for_provider`] but reuses a [`LocalImageCache`]
/// across calls so each unique local image file is read from disk at most
/// once per session (or once per modification for mutable files).
pub async fn prepare_messages_for_provider_cached<'a>(
    messages: &[ChatMessage],
    config: impl Into<ImagePreparationPolicy<'a>>,
    cache: &mut LocalImageCache,
) -> anyhow::Result<PreparedMessages> {
    prepare_messages_inner(messages, config.into(), Some(cache)).await
}

async fn prepare_messages_inner(
    messages: &[ChatMessage],
    policy: ImagePreparationPolicy<'_>,
    mut cache: Option<&mut LocalImageCache>,
) -> anyhow::Result<PreparedMessages> {
    let config = policy.config;
    // Strip loadable audio markers before any provider sees the history. Left
    // in place, an audio path reaches the model as literal text and fails
    // silently — the model typically hallucinates having played the file,
    // which is worse than an explicit degradation. `[IMAGE:...]` markers are
    // handled by the normalization below; other media kinds keep their
    // payloads for delivery. The shared seam borrows the input untouched when
    // no audio marker is present, so the common hot path stays allocation-free.
    let sanitized = sanitize_audio_markers(messages);
    let messages: &[ChatMessage] = &sanitized;

    let (max_images, max_image_size_mb) = config.effective_limits();
    let max_bytes = max_image_size_mb.saturating_mul(1024 * 1024);

    warn_on_legacy_carrier_markers(messages);

    let current_turn_tool_indices = current_turn_tool_result_indices(messages);
    let (total_images, total_rejected) = scan_image_marker_counts_with_current_turn_tool_results(
        messages,
        &current_turn_tool_indices,
    );

    if total_images == 0 && total_rejected == 0 {
        return Ok(PreparedMessages {
            messages: messages
                .iter()
                .enumerate()
                .map(|(index, message)| {
                    replay_message_without_stale_tool_images(
                        index,
                        message,
                        &current_turn_tool_indices,
                    )
                })
                .collect(),
            contains_images: false,
            submitted_image_ids: Vec::new(),
            newest_user_image_ids: Vec::new(),
        });
    }

    // Apply per-request image cap and age trimming *before* normalization to
    // bound the number of candidates we decode. Full pixel validation is now
    // CPU and memory intensive (unlike the prior header-only sniff), so
    // decoding every candidate in a long history would create an unbounded
    // resource sink even though only `max_images` are sent to the provider.
    //
    // Trade-off: a failed newer image can now consume budget and evict an
    // older valid one. This is acceptable because (1) the aggregate decode
    // budget further bounds total work, (2) most images that pass the
    // encoded-byte check will decode successfully, and (3) preventing the
    // resource exhaustion hazard takes precedence over the marginal UX loss.
    // First pass: apply age-based trimming when configured.
    let age_trimmed = if config.max_image_turns > 0 {
        let before = count_image_markers_with_current_turn_tool_results(
            messages,
            &current_turn_tool_indices,
        );
        let trimmed = trim_images_by_age(messages, config.max_image_turns);
        let after = count_image_markers_with_current_turn_tool_results(
            &trimmed,
            &current_turn_tool_indices,
        );
        if after < before {
            // Indices into the sanitized input list of this preparation,
            // the list the trims now consume directly, zero-based, system
            // message included: the span the age trim rewrote in this
            // request, relative to that same input.
            let span = trimmed_span(messages, &trimmed);
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "max_image_turns": config.max_image_turns,
                        "images_before": before,
                        "images_after": after,
                        "images_dropped": before - after,
                        "first_trimmed_index": span.map(|s| s.0),
                        "last_trimmed_index": span.map(|s| s.1),
                    })),
                "multimodal: age-trimmed old images from conversation history"
            );
        }
        trimmed
    } else {
        messages.to_vec()
    };

    // Second pass: apply per-request image cap before normalization.
    // The trim runs before the event so its attrs can name the span of
    // messages this request's trim rewrote; see `trimmed_span` for what the
    // indices mean and how consecutive events relate.
    let images_before_cap = count_image_markers_with_current_turn_tool_results(
        &age_trimmed,
        &current_turn_tool_indices,
    );
    let candidate_messages = if images_before_cap > max_images {
        let trimmed = trim_old_images(&age_trimmed, max_images);
        // Indices into the sanitized input list of this preparation, the
        // list the trims now consume directly, zero-based, system message
        // included: the span the cap trim rewrote in this request, relative
        // to that same input.
        let span = trimmed_span(&age_trimmed, &trimmed);
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "images_before_cap": images_before_cap,
                    "max_images": max_images,
                    "first_trimmed_index": span.map(|s| s.0),
                    "last_trimmed_index": span.map(|s| s.1),
                    "images_evicted": images_before_cap
                        - count_image_markers_with_current_turn_tool_results(
                            &trimmed,
                            &current_turn_tool_indices,
                        ),
                })),
            "multimodal: image cap exceeded, trimming oldest images"
        );
        trimmed
    } else {
        age_trimmed
    };

    // Track aggregate decode budget across all normalization in this call.
    let mut remaining_decode_budget = AGGREGATE_DECODE_BUDGET_BYTES;

    // Walk newest-first so the budget is spent on the most recent images and
    // exhaustion sheds the oldest ones. Iterating oldest-first would let stale
    // history consume the budget and drop the image the user just sent, which
    // also contradicts `trim_old_images`. Message order is restored below;
    // `index` remains the original position, so the age/tool-replay decisions
    // keyed on it are unaffected by the traversal direction.
    let mut normalized_messages = Vec::with_capacity(candidate_messages.len());
    for (index, message) in candidate_messages.iter().enumerate().rev() {
        if !should_normalize_message_images(index, message, &current_turn_tool_indices) {
            normalized_messages.push(replay_message_without_stale_tool_images(
                index,
                message,
                &current_turn_tool_indices,
            ));
            continue;
        }

        if !message.attachments.is_empty() {
            normalized_messages.push(
                normalize_structured_attachments(
                    message,
                    config,
                    max_bytes,
                    policy.nat64_prefixes,
                    &ImageNormalizeCtx {
                        message_index: index,
                        role: &message.role,
                    },
                    cache.as_deref_mut(),
                    &mut remaining_decode_budget,
                )
                .await,
            );
            continue;
        }

        if is_tool_result_message(message) {
            // Current-turn carrier: normalize the declared attachments at the
            // fixed position. Legacy and text-only carriers pass through with
            // the body untouched — a carrier body is never scanned for
            // markers.
            match normalize_carrier_attachments(
                message,
                config,
                max_bytes,
                policy.nat64_prefixes,
                &ImageNormalizeCtx {
                    message_index: index,
                    role: &message.role,
                },
                cache.as_deref_mut(),
                &mut remaining_decode_budget,
            )
            .await
            {
                Some((prepared, _contains_images)) => {
                    normalized_messages.push(prepared);
                }
                None => normalized_messages.push(message.clone()),
            }
            continue;
        }

        let parsed = parse_image_markers_inner(&message.content, ParseMode::RewriteAndCollect);
        let cleaned_text = parsed.cleaned;
        let refs = parsed.refs;
        if refs.is_empty() {
            // A message with no loadable marker leaves preparation
            // byte-for-byte as it arrived, matching the no-image fast path
            // above: the rewritten text is whitespace-trimmed, and applying
            // it here would strip leading indentation from user-supplied
            // code whenever some other message in the history carries an
            // image. Only a rejected marker changes the text, and that
            // rewrite must still be dispatched in place of the raw marker.
            let content = if parsed.rejected_count == 0 {
                message.content.clone()
            } else {
                cleaned_text
            };
            normalized_messages.push(ChatMessage {
                content,
                ..message.clone()
            });
            continue;
        }

        let normalized = normalize_image_references(
            &refs,
            config,
            max_bytes,
            policy.nat64_prefixes,
            &ImageNormalizeCtx {
                message_index: index,
                role: &message.role,
            },
            cache.as_deref_mut(),
            &mut remaining_decode_budget,
        )
        .await;
        let content = compose_multimodal_content(
            &cleaned_text,
            &normalized.data_uris,
            normalized.skipped_count,
            refs.len(),
        );
        normalized_messages.push(ChatMessage {
            content,
            ..message.clone()
        });
    }

    // Undo the newest-first traversal: callers require original order.
    normalized_messages.reverse();
    note_text_only_followups(messages, &mut normalized_messages);

    // No post-normalization trim: both the age trim and the per-request cap
    // already ran above, before any decode. Normalization emits at most one
    // marker per *successful* reference, so the marker count can only shrink
    // from here — re-running either trim would be a guaranteed no-op.

    let submitted_image_ids = provider_image_ids(&normalized_messages);
    let newest_user_image_ids = normalized_messages
        .iter()
        .rev()
        .find(|message| message.role == "user" && !is_tool_result_message(message))
        .map(provider_image_ids_in_message)
        .unwrap_or_default();

    Ok(PreparedMessages {
        contains_images: !submitted_image_ids.is_empty(),
        messages: normalized_messages,
        submitted_image_ids,
        newest_user_image_ids,
    })
}

fn provider_image_ids_in_message(message: &ChatMessage) -> Vec<ProviderImageId> {
    let references = message_image_references(message);
    references
        .iter()
        .map(|reference| ProviderImageId::from_reference(reference))
        .collect()
}

/// Return normalized image identities in provider wire order.
pub fn provider_image_ids(messages: &[ChatMessage]) -> Vec<ProviderImageId> {
    let current_turn_tool_indices = current_turn_tool_result_indices(messages);
    messages
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            should_normalize_message_images(*index, message, &current_turn_tool_indices)
        })
        .flat_map(|(_, message)| provider_image_ids_in_message(message))
        .collect()
}

fn omit_provider_image_ids_from_content(content: &str, omitted: &[ProviderImageId]) -> String {
    let (mut text, references) = parse_image_markers(content);
    if references.is_empty() {
        return content.to_string();
    }

    let retained: Vec<String> = references
        .iter()
        .filter(|reference| !omitted.contains(&ProviderImageId::from_reference(reference)))
        .cloned()
        .collect();
    if retained.len() == references.len() {
        return content.to_string();
    }
    if retained.is_empty() {
        // Leave a fixed trace of the removed images, so a captioned message
        // still reads as an image message rather than a text-only follow-up.
        let caption = text.trim();
        text = if caption.is_empty() {
            IMAGE_REMOVED_PLACEHOLDER.to_string()
        } else {
            format!("{caption}\n\n{IMAGE_REMOVED_PLACEHOLDER}")
        };
    }
    compose_multimodal_message(&text, &retained)
}

/// Build a provider-only replay view with selected normalized images removed.
/// The caller retains canonical history unchanged.
pub fn omit_provider_image_ids(
    messages: &[ChatMessage],
    omitted: &[ProviderImageId],
) -> Vec<ChatMessage> {
    if omitted.is_empty() {
        return messages.to_vec();
    }

    messages
        .iter()
        .zip(image_marker_dispositions(messages))
        .map(|(message, disposition)| {
            if disposition != ImageMarkerDisposition::Normalized {
                return message.clone();
            }

            if !message.attachments.is_empty() {
                let attachments: Vec<AttachmentReference> = message
                    .attachments
                    .iter()
                    .filter(|attachment| {
                        attachment.kind != AttachmentKind::Image
                            || !omitted
                                .contains(&ProviderImageId::from_reference(&attachment.target))
                    })
                    .cloned()
                    .collect();
                return ChatMessage {
                    attachments,
                    ..message.clone()
                };
            }

            if let Some(parts) = classify(&message.role, &message.content) {
                let retained: Vec<AttachmentReference> = parts
                    .attachments
                    .iter()
                    .filter(|marker| {
                        marker.kind != AttachmentKind::Image
                            || !omitted.contains(&ProviderImageId::from_reference(&marker.target))
                    })
                    .cloned()
                    .collect();
                if retained.len() == parts.attachments.len() {
                    return message.clone();
                }
                return ChatMessage {
                    content: rebuild_carrier(&message.role, &message.content, &parts, &retained),
                    ..message.clone()
                };
            }

            ChatMessage {
                content: omit_provider_image_ids_from_content(&message.content, omitted),
                ..message.clone()
            }
        })
        .collect()
}
/// Strip image markers from user messages older than `max_turns` conversation
/// turns, where a turn opens at a user message that is not a prompt-mode
/// tool-result carrier. Carriers never advance the turn count and are never
/// stripped here; the stale-tool rule and the post-normalization image cap
/// govern their lifetime, as the `max_image_turns` schema doc documents.
fn trim_images_by_age(messages: &[ChatMessage], max_turns: usize) -> Vec<ChatMessage> {
    // Count real user turns from the end to find the cutoff index.
    let mut user_turn_count = 0usize;
    let mut cutoff = 0usize; // messages at index < cutoff are "too old"
    for (i, m) in messages.iter().enumerate().rev() {
        if m.role == "user" && !is_tool_result_message(m) {
            user_turn_count += 1;
            if user_turn_count > max_turns {
                // Everything up to and including this index is too old.
                cutoff = i + 1;
                break;
            }
        }
    }

    if cutoff == 0 {
        return messages.to_vec();
    }

    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i < cutoff && m.role == "user" && !is_tool_result_message(m) {
                if !m.attachments.is_empty() {
                    return ChatMessage {
                        content: if m.content.trim().is_empty() {
                            IMAGE_REMOVED_PLACEHOLDER.to_string()
                        } else {
                            format!("{}\n\n{IMAGE_REMOVED_PLACEHOLDER}", m.content)
                        },
                        attachments: m
                            .attachments
                            .iter()
                            .filter(|attachment| attachment.kind != AttachmentKind::Image)
                            .cloned()
                            .collect(),
                        ..m.clone()
                    };
                }
                let parsed = parse_image_markers_inner(&m.content, ParseMode::RewriteOnly);
                // An empty candidate list is not "no change": a rejected
                // marker rewrites the text without ever producing a
                // candidate.
                if parsed.loadable_count == 0 && parsed.rejected_count == 0 {
                    return m.clone();
                }
                let text = if parsed.cleaned.trim().is_empty() {
                    IMAGE_REMOVED_PLACEHOLDER.to_string()
                } else {
                    parsed.cleaned
                };
                ChatMessage {
                    content: text,
                    ..m.clone()
                }
            } else {
                m.clone()
            }
        })
        .collect()
}

/// How many of `total` images survive the per-request cap of `max_images`.
///
/// Under the cap every image survives. Past it, eviction drops to a low-water
/// mark of `max_images - max_images / 2` (4 -> 2, 8 -> 4, 16 -> 8), then lets
/// the count climb back to the cap before the next eviction. Evicting an image
/// rewrites the message that held it, which invalidates a provider's cached
/// prompt prefix from that message on; evicting in batches means a session
/// past the cap pays that rewrite once every `max_images / 2 + 1` new images
/// instead of on every one.
///
/// The result depends only on `total`, never on earlier requests: while the
/// count stays within one batch, the same oldest images are evicted and the
/// earlier messages of the request are unchanged.
fn images_kept_under_cap(total: usize, max_images: usize) -> usize {
    if total <= max_images {
        return total;
    }
    let low_water = max_images - max_images / 2;
    let batch = max_images / 2 + 1;
    low_water + (total - max_images - 1) % batch
}

/// Strip image markers from older messages (oldest first) until the total
/// image count is down to [`images_kept_under_cap`]. Keeps the text content of
/// each message.
///
/// Eviction is per image, not per message: exactly the oldest
/// `total - images_kept_under_cap(total, max_images)` images are dropped, so a
/// message holding more images than remain to drop keeps its newest ones
/// instead of losing all of them.
fn trim_old_images(messages: &[ChatMessage], max_images: usize) -> Vec<ChatMessage> {
    let current_turn_tool_indices = current_turn_tool_result_indices(messages);
    // Find which messages (by index) contain images, oldest first.
    let image_positions: Vec<(usize, usize)> = messages
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            should_normalize_message_images(*index, message, &current_turn_tool_indices)
        })
        .filter_map(|(i, m)| {
            let count = count_message_images(m);
            if count > 0 { Some((i, count)) } else { None }
        })
        .collect();

    // Determine how many images to drop (from the oldest messages).
    let total: usize = image_positions.iter().map(|(_, c)| c).sum();
    let mut to_drop = total - images_kept_under_cap(total, max_images);

    // Record how many images to drop per message, oldest first. A message is
    // only partially trimmed when it holds more images than remain to drop:
    // marking the whole message would evict images the budget still allows and
    // leave the request under the kept count (a single message holding more
    // than `max_images` would otherwise lose all of them).
    let mut drop_counts = std::collections::HashMap::new();
    for &(idx, count) in &image_positions {
        if to_drop == 0 {
            break;
        }
        let drop_here = to_drop.min(count);
        drop_counts.insert(idx, drop_here);
        to_drop -= drop_here;
    }

    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let Some(&drop_here) = drop_counts.get(&i) else {
                return replay_message_without_stale_tool_images(i, m, &current_turn_tool_indices);
            };

            trim_message_images(m, drop_here)
        })
        .collect()
}

/// First and last index whose role or content differs between a trim's
/// stage input and its stage output, or `None` when the trim changed
/// nothing. Both indices are into this preparation's sanitized input
/// list, the list the trims now consume directly (the cap trim's stage
/// input is the age-trimmed view of that list, position for position),
/// zero-based, system message included: the span names what the trim
/// rewrote in THIS request, relative to that same request's own untrimmed
/// input. The comparison never touches the previous request, and the event
/// itself does not know it. Consecutive events for one conversation can
/// still be compared by a reader: a `last_trimmed_index` that grew alongside
/// a grown `images_evicted` marks the request whose new image moved the
/// eviction frontier, while an unchanged pair means no new rewrite.
fn trimmed_span(before: &[ChatMessage], after: &[ChatMessage]) -> Option<(usize, usize)> {
    let differs = |(a, b): (&ChatMessage, &ChatMessage)| {
        a.role != b.role || a.content != b.content || a.attachments != b.attachments
    };
    before
        .iter()
        .zip(after.iter())
        .position(differs)
        .zip(before.iter().zip(after.iter()).rposition(differs))
}

/// Drop the `drop_here` oldest image markers from `text`, keeping the newest.
///
/// The retained set is selected from the borrowed span offsets the rewrite
/// pass records while stripping every marker from the cleaned text; only the
/// retained references are then collapsed into owned strings. A message
/// holding many more images than the budget allows must not materialize the
/// bodies being evicted — ownership is reserved for the surviving set, the
/// same contract the counting passes keep.
fn trim_image_markers(text: &str, drop_here: usize) -> String {
    let parsed = parse_image_markers_inner(text, ParseMode::RewriteOnly);
    // Newest images within the message survive, matching the oldest-first
    // eviction order across messages.
    let retained_spans = parsed.loadable_spans.get(drop_here..).unwrap_or(&[]);
    if retained_spans.is_empty() {
        if parsed.cleaned.trim().is_empty() {
            IMAGE_REMOVED_PLACEHOLDER.to_string()
        } else {
            parsed.cleaned
        }
    } else {
        let retained: Vec<String> = retained_spans
            .iter()
            .map(|&(start, end)| {
                let candidate = collapse_wrapped_marker(
                    text.get(start..end)
                        .expect("marker bounds are on UTF-8 boundaries"),
                );
                #[cfg(test)]
                record_candidate_ownership(candidate.len());
                candidate.into_owned()
            })
            .collect();
        compose_multimodal_message(&parsed.cleaned, &retained)
    }
}

/// Apply [`trim_image_markers`] to a message, keeping a native tool-result JSON
/// envelope intact.
///
/// A `role = "tool"` message may carry a serialized `{"tool_call_id": ..,
/// "content": ..}` object. Trimming the serialized form would strip markers out
/// of the JSON *and* append the retained ones after the closing brace, leaving
/// text that no longer parses — the provider serializers then lose
/// `tool_call_id` and cannot emit a native tool result. Unwrap first, trim the
/// inner `content`, and re-serialize with the rest of the envelope untouched,
/// mirroring [`strip_tool_result_image_markers`] and
/// [`normalize_carrier_attachments`].
fn trim_message_images(message: &ChatMessage, drop_here: usize) -> ChatMessage {
    if !message.attachments.is_empty() {
        let mut dropped = 0;
        let attachments = message
            .attachments
            .iter()
            .filter(|attachment| {
                if attachment.kind == AttachmentKind::Image && dropped < drop_here {
                    dropped += 1;
                    false
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        return ChatMessage {
            attachments,
            ..message.clone()
        };
    }
    // A declared carrier drops its oldest image attachments at the fixed
    // position; the body is never touched. Non-image attachments always
    // survive the image cap.
    if let Some(parts) = classify(&message.role, &message.content)
        && parts.declared
    {
        let mut dropped = 0usize;
        let retained: Vec<AttachmentReference> = parts
            .attachments
            .iter()
            .filter(|marker| {
                if marker.kind == AttachmentKind::Image && dropped < drop_here {
                    dropped += 1;
                    false
                } else {
                    true
                }
            })
            .cloned()
            .collect();
        return ChatMessage {
            content: rebuild_carrier(&message.role, &message.content, &parts, &retained),
            ..message.clone()
        };
    }

    if message.role == "tool"
        && let Ok(serde_json::Value::Object(mut obj)) =
            serde_json::from_str::<serde_json::Value>(&message.content)
        && let Some(serde_json::Value::String(inner)) = obj.get("content").cloned()
    {
        let trimmed = trim_image_markers(&inner, drop_here);
        obj.insert("content".to_string(), serde_json::Value::String(trimmed));
        return ChatMessage {
            content: serde_json::Value::Object(obj).to_string(),
            ..message.clone()
        };
    }

    ChatMessage {
        content: trim_image_markers(&message.content, drop_here),
        ..message.clone()
    }
}

fn compose_multimodal_message(text: &str, data_uris: &[String]) -> String {
    let mut content = String::new();
    let trimmed = text.trim();

    if !trimmed.is_empty() {
        content.push_str(trimmed);
        content.push_str("\n\n");
    }

    for (index, data_uri) in data_uris.iter().enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(IMAGE_MARKER_PREFIX);
        content.push_str(data_uri);
        content.push(']');
    }

    content
}

struct NormalizedImageReferences {
    data_uris: Vec<String>,
    skipped_count: usize,
}

/// Context attached to image-skip log events so callers can be identified.
struct ImageNormalizeCtx<'a> {
    /// Zero-based index of this message in the conversation history.
    message_index: usize,
    /// Role of the message containing the image reference.
    role: &'a str,
}

/// Structured attributes for a skipped-image event.
///
/// The raw reference is deliberately **not** included. `source_kind` carries
/// the reference class (local / remote / data), which is what an operator
/// needs to locate the failing path, while the reference itself would leak
/// untrusted input into logs: a local path exposes workspace or user naming,
/// a remote URL can carry query credentials or a private endpoint, and a data
/// URI exposes the image/base64 prefix. `reason` is the sanitized decoder
/// message, which already has the source scrubbed from it.
fn skipped_image_log_attrs(
    ctx: &ImageNormalizeCtx<'_>,
    reference: &str,
    error_kind: &str,
    error_reason: Option<&str>,
) -> ::serde_json::Value {
    ::serde_json::json!({
        "message_index": ctx.message_index,
        "message_role": ctx.role,
        "source_kind": image_reference_kind(reference),
        "error_kind": error_kind,
        "reason": error_reason.unwrap_or(""),
    })
}

async fn normalize_image_references(
    refs: &[String],
    config: &MultimodalConfig,
    max_bytes: usize,
    nat64_prefixes: &[String],
    ctx: &ImageNormalizeCtx<'_>,
    mut cache: Option<&mut LocalImageCache>,
    remaining_budget: &mut u64,
) -> NormalizedImageReferences {
    let mut data_uris = Vec::with_capacity(refs.len());
    let mut skipped_count = 0usize;

    for reference in refs {
        match normalize_image_reference(
            reference,
            config,
            max_bytes,
            nat64_prefixes,
            cache.as_deref_mut(),
            &mut *remaining_budget,
        )
        .await
        {
            Ok(data_uri) => {
                if let Some(cache) = cache.as_deref_mut() {
                    cache.clear_reported_failures(reference);
                }
                data_uris.push(data_uri);
            }
            Err(error) => {
                skipped_count += 1;
                let error_kind = multimodal_error_kind(&error);
                let should_report = cache
                    .as_deref_mut()
                    .is_none_or(|cache| cache.should_report_failure(reference, error_kind));
                if !should_report {
                    continue;
                }
                let error_reason = multimodal_error_reason(&error);
                let attrs =
                    skipped_image_log_attrs(ctx, reference, error_kind, error_reason.as_deref());
                let is_tool_role = ctx.role == "tool";
                let is_recoverable_load_failure = matches!(
                    error_kind,
                    "image_source_not_found"
                        | "local_read_failed"
                        | "remote_fetch_failed"
                        | "invalid_marker"
                        | "corrupt_image"
                );
                if is_tool_role && is_recoverable_load_failure {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_attrs(attrs),
                        "skipping multimodal marker in tool result (likely not a real attachment)"
                    );
                } else {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(attrs),
                        "skipping multimodal image that could not be loaded"
                    );
                }
            }
        }
    }

    NormalizedImageReferences {
        data_uris,
        skipped_count,
    }
}

/// Model-facing note appended to a text-only user message that follows an
/// earlier user image (see `note_text_only_followups`). Provider context, not
/// localized UI text.
const EARLIER_IMAGES_NOTE: &str =
    "Note: no new image is attached to this message; any images above were sent earlier.";

/// Text left in place of a message's images once all of them are removed:
/// the whole content of an image-only message, or the end of a captioned one.
const IMAGE_REMOVED_PLACEHOLDER: &str = "[image removed from history]";

/// Shared wording of the note for images that could not be loaded.
const SKIPPED_IMAGE_NOTE_TAIL: &str = "attached image(s) could not be loaded";

/// Whether `content` is what an earlier pass left of an image message: the
/// removed-image placeholder, the rejected-marker note, or the could-not-load
/// note, each in the form those passes write it. Such a message is not a
/// text-only follow-up.
fn shows_image_outcome(content: &str) -> bool {
    let content = content.trim_end();
    content.ends_with(IMAGE_REMOVED_PLACEHOLDER)
        || content.contains(REJECTED_IMAGE_MARKER_NOTE)
        || content
            .strip_suffix('.')
            .is_some_and(|rest| rest.ends_with(SKIPPED_IMAGE_NOTE_TAIL))
}

/// Whether `message` is a user message that an earlier pass left showing what
/// became of its images, and that a later pass, which each provider runs, knows
/// by its end. Text added to it has to go in front. A rejected marker's note is
/// found anywhere, so it does not count.
pub fn ends_with_image_outcome(message: &ChatMessage) -> bool {
    message.role == "user"
        && !is_tool_result_carrier(&message.role, &message.content)
        && !message.content.contains(REJECTED_IMAGE_MARKER_NOTE)
        && shows_image_outcome(&message.content)
}

/// Earlier user images are re-sent on every turn (their path markers stay in
/// history so a deferred image remains available), and nothing marks them as
/// old, so a text-only user message after one gets a note saying no new image
/// is attached. The decision reads only this request's input for that message
/// and the ones before it, so the note never changes once written and the
/// provider prompt-cache prefix stays stable. Providers prepare messages the
/// runtime already prepared, so a message that already holds the note, or that
/// an earlier pass reduced to an image outcome, is left unchanged.
///
/// A text-only user message is prepared verbatim, so `prepared[i]` still
/// equals `input[i]` wherever the note is added.
fn note_text_only_followups(input: &[ChatMessage], prepared: &mut [ChatMessage]) {
    debug_assert_eq!(input.len(), prepared.len());
    let mut earlier_image = false;
    for (message, prepared) in input.iter().zip(prepared.iter_mut()) {
        if message.role != "user" || is_tool_result_message(message) {
            continue;
        }
        if message_image_marker_counts(message) != (0, 0) {
            earlier_image = true;
        } else if earlier_image
            && !message.content.contains(EARLIER_IMAGES_NOTE)
            && !shows_image_outcome(&message.content)
        {
            prepared.content.push_str("\n\n");
            prepared.content.push_str(EARLIER_IMAGES_NOTE);
        }
    }
}

fn compose_multimodal_content(
    text: &str,
    data_uris: &[String],
    skipped_count: usize,
    total_refs: usize,
) -> String {
    if skipped_count == 0 {
        return compose_multimodal_message(text, data_uris);
    }

    let text_with_note = append_skipped_image_note(text, skipped_count, total_refs);
    if data_uris.is_empty() {
        text_with_note.trim().to_string()
    } else {
        compose_multimodal_message(&text_with_note, data_uris)
    }
}

fn append_skipped_image_note(text: &str, skipped_count: usize, total_refs: usize) -> String {
    if skipped_count == 0 {
        return text.to_string();
    }

    // This note is model-facing provider context, not direct localized UI text.
    let note = if skipped_count == total_refs {
        format!("{skipped_count} {SKIPPED_IMAGE_NOTE_TAIL}")
    } else {
        format!("{skipped_count} of {total_refs} {SKIPPED_IMAGE_NOTE_TAIL}")
    };

    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("Note: {note}.")
    } else {
        format!("{trimmed}\n\nNote: {note}.")
    }
}

fn image_reference_kind(reference: &str) -> &'static str {
    if reference.starts_with("data:") {
        "data"
    } else if reference.starts_with("http://") || reference.starts_with("https://") {
        "remote"
    } else {
        "local"
    }
}

fn multimodal_error_kind(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<MultimodalError>() {
        Some(MultimodalError::TooManyImages { .. }) => "too_many_images",
        Some(MultimodalError::ImageTooLarge { .. }) => "image_too_large",
        Some(MultimodalError::UnsupportedMime { .. }) => "unsupported_mime",
        Some(MultimodalError::RemoteFetchDisabled { .. }) => "remote_fetch_disabled",
        Some(MultimodalError::ImageSourceNotFound { .. }) => "image_source_not_found",
        Some(MultimodalError::InvalidMarker { .. }) => "invalid_marker",
        Some(MultimodalError::RemoteFetchFailed { .. }) => "remote_fetch_failed",
        Some(MultimodalError::LocalReadFailed { .. }) => "local_read_failed",
        Some(MultimodalError::CorruptImage { .. }) => "corrupt_image",
        None => "unknown",
    }
}

fn multimodal_error_reason(error: &anyhow::Error) -> Option<String> {
    match error.downcast_ref::<MultimodalError>() {
        Some(MultimodalError::InvalidMarker { input, reason })
        | Some(MultimodalError::RemoteFetchFailed { input, reason })
        | Some(MultimodalError::LocalReadFailed { input, reason }) => {
            Some(reason.replace(input, "<source>"))
        }
        Some(MultimodalError::CorruptImage { input, reason, .. }) => {
            Some(reason.replace(input, "<source>"))
        }
        _ => None,
    }
}

async fn normalize_image_reference(
    source: &str,
    config: &MultimodalConfig,
    max_bytes: usize,
    nat64_prefixes: &[String],
    cache: Option<&mut LocalImageCache>,
    remaining_budget: &mut u64,
) -> anyhow::Result<String> {
    if source.starts_with(EPHEMERAL_PNG_REFERENCE_PREFIX) {
        let bytes = EPHEMERAL_PNG_REGISTRY
            .try_with(|registry| registry.borrow().get(source))
            .map_err(|_| anyhow::Error::msg("ephemeral PNG reference is outside its turn scope"))?
            .ok_or_else(|| anyhow::Error::msg("ephemeral PNG reference is not registered"))?;
        validate_size(EPHEMERAL_PNG_INPUT, bytes.len(), max_bytes)?;
        validate_mime(EPHEMERAL_PNG_INPUT, "image/png")?;
        validate_within_budget(EPHEMERAL_PNG_INPUT, "image/png", &bytes, remaining_budget).await?;
        return Ok(format!(
            "data:image/png;base64,{}",
            STANDARD.encode(bytes.as_slice())
        ));
    }
    if source.starts_with("data:") {
        return normalize_data_uri(source, max_bytes, remaining_budget).await;
    }

    if source.starts_with("http://") || source.starts_with("https://") {
        if !config.allow_remote_fetch {
            return Err(MultimodalError::RemoteFetchDisabled {
                input: source.to_string(),
            }
            .into());
        }

        // Keep the HTTP transport future out of the enclosing agent turn's
        // future type. Local and inline image preparation stay allocation-free here.
        use futures_util::FutureExt as _;
        return normalize_remote_image(source, max_bytes, nat64_prefixes, remaining_budget)
            .boxed()
            .await;
    }

    match cache {
        Some(c) => normalize_local_image_cached(source, max_bytes, c, remaining_budget).await,
        None => normalize_local_image(source, max_bytes, remaining_budget).await,
    }
}

async fn normalize_data_uri(
    source: &str,
    max_bytes: usize,
    remaining_budget: &mut u64,
) -> anyhow::Result<String> {
    // Bound the marker length before doing anything that allocates from it.
    //
    // Every subsequent branch — `source.find(',')`, header checks,
    // `validate_mime`, and `STANDARD.decode` — can only run on a string that
    // is already owned or about to be owned. Without this check, a malformed
    // or unsupported header causes an error branch to call `source.to_string()`
    // before the encoded-payload ceiling is ever reached, allocating a second
    // full copy of attacker-controlled input. Checking the total source length
    // here keeps all of them bounded: even a header that is entirely zeros
    // contributes at most `max_encoded_len + DATA_URI_HEADER_SLACK_BYTES` to
    // the rejection path.
    let max_encoded_len = max_bytes
        .div_ceil(3)
        .saturating_mul(4)
        .saturating_add(BASE64_LENGTH_SLACK_BYTES);
    let max_source_len = max_encoded_len.saturating_add(DATA_URI_HEADER_SLACK_BYTES);
    if source.len() > max_source_len {
        return Err(MultimodalError::ImageTooLarge {
            input: "[data URI]".to_string(),
            size_bytes: source.len(),
            max_bytes: max_source_len,
        }
        .into());
    }

    let Some(comma_idx) = source.find(',') else {
        return Err(MultimodalError::InvalidMarker {
            input: "[data URI]".to_string(),
            reason: "expected data URI payload".to_string(),
        }
        .into());
    };

    let header = source
        .get(..comma_idx)
        .expect("comma is on a UTF-8 boundary");
    let payload = source
        .get(comma_idx + 1..)
        .expect("comma is on a UTF-8 boundary")
        .trim();

    if !header.contains(";base64") {
        return Err(MultimodalError::InvalidMarker {
            input: "[data URI]".to_string(),
            reason: "only base64 data URIs are supported".to_string(),
        }
        .into());
    }

    let mime = header
        .trim_start_matches("data:")
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    // Pass the category label rather than `source`: the MIME type is already
    // embedded in a separate field, so the full URI text adds no diagnostic
    // value and would copy controlled input into the error message.
    validate_mime("[data URI]", &mime)?;

    // Reject on the *encoded* length before decoding.
    //
    // `STANDARD.decode` allocates its output buffer from the length of the
    // input it is given, so decoding first and size-checking afterwards lets an
    // oversized marker allocate before any limit applies. This runs on the
    // async preparation task, outside the `spawn_blocking` boundary that
    // isolates pixel decoding, so it is the one allocation on this path that
    // nothing else bounds.
    //
    // Base64 encodes 3 bytes as 4 characters, so `max_bytes` decoded needs at
    // most `ceil(max_bytes / 3) * 4` characters. Padding and any embedded
    // whitespace are covered by rounding up, which keeps the ceiling generous
    // enough never to reject a payload that would have passed `validate_size`.
    let max_encoded_len = max_bytes
        .div_ceil(3)
        .saturating_mul(4)
        .saturating_add(BASE64_LENGTH_SLACK_BYTES);
    if payload.len() > max_encoded_len {
        // Report the ceiling in terms of the encoded length, not the payload
        // itself. Copying the attacker-controlled source into the error message
        // would allocate a full second copy of the oversized input; using a
        // category label keeps the rejection bounded.
        return Err(MultimodalError::ImageTooLarge {
            input: "[data URI]".to_string(),
            size_bytes: payload.len(),
            max_bytes: max_encoded_len,
        }
        .into());
    }

    #[cfg(test)]
    record_base64_decode_call();

    let decoded = STANDARD
        .decode(payload)
        .map_err(|error| MultimodalError::InvalidMarker {
            input: source.to_string(),
            reason: format!("invalid base64 payload: {error}"),
        })?;

    validate_size(source, decoded.len(), max_bytes)?;

    validate_within_budget(source, &mime, &decoded, remaining_budget).await?;

    Ok(format!("data:{mime};base64,{}", STANDARD.encode(decoded)))
}

const MULTIMODAL_REMOTE_PROXY_SERVICE_KEY: &str = "tool.http_request";
const MULTIMODAL_PROXY_PINNING_ERROR: &str = "remote image fetch cannot use a configured runtime proxy while enforcing validated DNS pinning; disable proxy for this service or disable multimodal.allow_remote_fetch";

fn validate_remote_image_ips(
    host: &str,
    ips: &[std::net::IpAddr],
    nat64_prefixes: &[String],
) -> anyhow::Result<()> {
    let prefixes =
        zeroclaw_infra::net_guard::parse_nat64_prefixes(nat64_prefixes, "security.nat64_prefixes")?;
    zeroclaw_infra::net_guard::validate_resolved_ips_are_public(host, ips, &prefixes)
}

fn build_pinned_remote_image_client(
    source: &str,
    host: &str,
    resolved_addrs: &[std::net::SocketAddr],
    proxy_config: &zeroclaw_config::schema::ProxyConfig,
) -> Result<Client, MultimodalError> {
    if proxy_config.should_apply_to_service(MULTIMODAL_REMOTE_PROXY_SERVICE_KEY) {
        return Err(MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: MULTIMODAL_PROXY_PINNING_ERROR.to_string(),
        });
    }

    if let Some(variable) = zeroclaw_config::schema::environment_proxy_for_url(source) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"proxy_variable": variable})),
            "multimodal: environment proxy ignored to preserve validated DNS pin"
        );
    }

    // Select direct transport explicitly (`.no_proxy()`) so reqwest never routes
    // past the validated DNS pin through an independently resolving proxy.
    let builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    let builder = if host.parse::<std::net::IpAddr>().is_ok() {
        builder
    } else {
        builder.resolve_to_addrs(host, resolved_addrs)
    };
    builder
        .build()
        .map_err(|error| MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("failed to build pinned HTTP client: {error}"),
        })
}

async fn resolve_remote_image_addrs(
    source: &str,
    parsed: &reqwest::Url,
    port: u16,
) -> Result<(String, Vec<std::net::SocketAddr>), MultimodalError> {
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: "URL missing host".to_string(),
        })?;
    // `Url::host_str()` wraps IPv6 literals in `[...]` (e.g. `[2606:4700:4700::1111]`).
    // Unwrap brackets before parsing as an IP literal so public IPv6 image URLs
    // do not fail numeric address parsing or `lookup_host`.
    let bare_host = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host);
    if let Ok(ip) = bare_host.parse::<std::net::IpAddr>() {
        return Ok((ip.to_string(), vec![std::net::SocketAddr::new(ip, port)]));
    }
    let resolved_addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((bare_host, port))
        .await
        .map_err(|error| MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("DNS resolution failed: {error}"),
        })?
        .collect();
    if resolved_addrs.is_empty() {
        return Err(MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("DNS returned no addresses for {bare_host}"),
        });
    }
    Ok((bare_host.to_string(), resolved_addrs))
}

async fn normalize_remote_image(
    source: &str,
    max_bytes: usize,
    nat64_prefixes: &[String],
    remaining_budget: &mut u64,
) -> anyhow::Result<String> {
    let proxy_config = zeroclaw_config::schema::runtime_proxy_config();
    if proxy_config.should_apply_to_service(MULTIMODAL_REMOTE_PROXY_SERVICE_KEY) {
        return Err(MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: MULTIMODAL_PROXY_PINNING_ERROR.to_string(),
        }
        .into());
    }
    let parsed =
        reqwest::Url::parse(source).map_err(|error| MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("invalid URL: {error}"),
        })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("unsupported URL scheme: {}", parsed.scheme()),
        }
        .into());
    }
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: "URL missing host".to_string(),
        })?;
    let host_for_check = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host);
    if zeroclaw_infra::net_guard::is_private_or_local_host(host_for_check) {
        return Err(MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("blocked local or private host: {host_for_check}"),
        }
        .into());
    }
    let port =
        parsed
            .port_or_known_default()
            .ok_or_else(|| MultimodalError::RemoteFetchFailed {
                input: source.to_string(),
                reason: "URL missing known port".to_string(),
            })?;
    let (host, resolved_addrs) = resolve_remote_image_addrs(source, &parsed, port).await?;
    let resolved_ips: Vec<std::net::IpAddr> = resolved_addrs
        .iter()
        .map(std::net::SocketAddr::ip)
        .collect();
    validate_remote_image_ips(&host, &resolved_ips, nat64_prefixes).map_err(|error| {
        MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("blocked non-public address: {error}"),
        }
    })?;

    let pinned_client =
        build_pinned_remote_image_client(source, &host, &resolved_addrs, &proxy_config)?;

    let mut response = pinned_client.get(source).send().await.map_err(|error| {
        MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: error.to_string(),
        }
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(MultimodalError::RemoteFetchFailed {
            input: source.to_string(),
            reason: format!("HTTP {status}"),
        }
        .into());
    }

    if let Some(content_length) = response.content_length() {
        let content_length = usize::try_from(content_length).unwrap_or(usize::MAX);
        validate_size(source, content_length, max_bytes)?;
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);

    let mut bytes = Vec::new();
    while let Some(chunk) =
        response
            .chunk()
            .await
            .map_err(|error| MultimodalError::RemoteFetchFailed {
                input: source.to_string(),
                reason: error.to_string(),
            })?
    {
        let next_len = bytes.len().saturating_add(chunk.len());
        validate_size(source, next_len, max_bytes)?;
        bytes.extend_from_slice(&chunk);
    }

    validate_size(source, bytes.len(), max_bytes)?;

    let mime = detect_mime(None, bytes.as_ref(), content_type.as_deref()).ok_or_else(|| {
        MultimodalError::UnsupportedMime {
            input: source.to_string(),
            mime: "unknown".to_string(),
        }
    })?;

    validate_mime(source, &mime)?;

    validate_within_budget(source, &mime, bytes.as_ref(), remaining_budget).await?;

    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

async fn normalize_local_image(
    source: &str,
    max_bytes: usize,
    remaining_budget: &mut u64,
) -> anyhow::Result<String> {
    let path = Path::new(source);
    if !path.exists() || !path.is_file() {
        return Err(MultimodalError::ImageSourceNotFound {
            input: source.to_string(),
        }
        .into());
    }

    let metadata =
        tokio::fs::metadata(path)
            .await
            .map_err(|error| MultimodalError::LocalReadFailed {
                input: source.to_string(),
                reason: error.to_string(),
            })?;

    validate_size(
        source,
        usize::try_from(metadata.len()).unwrap_or(usize::MAX),
        max_bytes,
    )?;

    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| MultimodalError::LocalReadFailed {
            input: source.to_string(),
            reason: error.to_string(),
        })?;

    validate_size(source, bytes.len(), max_bytes)?;

    let mime =
        detect_mime(Some(path), &bytes, None).ok_or_else(|| MultimodalError::UnsupportedMime {
            input: source.to_string(),
            mime: "unknown".to_string(),
        })?;

    validate_mime(source, &mime)?;

    validate_within_budget(source, &mime, &bytes, remaining_budget).await?;

    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

/// Cache-aware local image loader. On a hit (path + metadata unchanged) returns
/// the stored data URI without touching the filesystem. Files under `/uploads/`
/// are content-addressed and treated as immutable — checked once, never re-read.
async fn normalize_local_image_cached(
    source: &str,
    max_bytes: usize,
    cache: &mut LocalImageCache,
    remaining_budget: &mut u64,
) -> anyhow::Result<String> {
    let path = Path::new(source);
    if !path.exists() || !path.is_file() {
        return Err(MultimodalError::ImageSourceNotFound {
            input: source.to_string(),
        }
        .into());
    }

    let metadata =
        tokio::fs::metadata(path)
            .await
            .map_err(|error| MultimodalError::LocalReadFailed {
                input: source.to_string(),
                reason: error.to_string(),
            })?;

    let file_len = metadata.len();
    let is_immutable = source.contains("/uploads/");
    let mtime: i64 = if is_immutable {
        0
    } else {
        metadata
            .modified()
            .ok()
            .and_then(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs() as i64)
            })
            .unwrap_or(0)
    };
    let cache_len = if is_immutable { 0 } else { file_len };

    validate_size(
        source,
        usize::try_from(file_len).unwrap_or(usize::MAX),
        max_bytes,
    )?;

    if let Some(cached) = cache.get(source, cache_len, mtime) {
        return Ok(cached.to_string());
    }

    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| MultimodalError::LocalReadFailed {
            input: source.to_string(),
            reason: error.to_string(),
        })?;

    validate_size(source, bytes.len(), max_bytes)?;

    let mime =
        detect_mime(Some(path), &bytes, None).ok_or_else(|| MultimodalError::UnsupportedMime {
            input: source.to_string(),
            mime: "unknown".to_string(),
        })?;

    validate_mime(source, &mime)?;

    validate_within_budget(source, &mime, &bytes, remaining_budget).await?;

    let data_uri = format!("data:{mime};base64,{}", STANDARD.encode(&bytes));
    cache.insert(source.to_string(), cache_len, mtime, data_uri.clone());
    Ok(data_uri)
}

fn validate_size(source: &str, size_bytes: usize, max_bytes: usize) -> anyhow::Result<()> {
    if size_bytes > max_bytes {
        return Err(MultimodalError::ImageTooLarge {
            input: source.to_string(),
            size_bytes,
            max_bytes,
        }
        .into());
    }

    Ok(())
}

fn validate_mime(source: &str, mime: &str) -> anyhow::Result<()> {
    if is_provider_image_mime(mime) {
        return Ok(());
    }

    Err(MultimodalError::UnsupportedMime {
        input: source.to_string(),
        mime: mime.to_string(),
    }
    .into())
}

/// Map a validated MIME type to the decoder format it selects.
fn image_format_for_mime(source: &str, mime: &str) -> anyhow::Result<image::ImageFormat> {
    match mime {
        "image/png" => Ok(image::ImageFormat::Png),
        "image/jpeg" => Ok(image::ImageFormat::Jpeg),
        "image/webp" => Ok(image::ImageFormat::WebP),
        "image/gif" => Ok(image::ImageFormat::Gif),
        _ => Err(MultimodalError::UnsupportedMime {
            input: source.to_string(),
            mime: mime.to_string(),
        }
        .into()),
    }
}

/// Extra bytes per pixel a **still WebP without alpha, or a lossless still with
/// alpha**, holds on top of its output buffer.
///
/// Lossless decode allocates a `width * height * 4` RGBA scratch and converts
/// it to the 3 B/px (`Rgb8`) output: scratch = 4 B/px. A lossless still with
/// alpha decodes straight into its 4 B/px (`Rgba8`) output: measured at 4.0 B/px
/// in total on 2364 to 2730 px files, so 5 is generous there. That is the
/// decode alone: the PNG that `webp_to_png` then encodes is not in the charge,
/// and for incompressible content the whole ingest was measured at up to
/// 18 B/px (127 MiB at 2730 px per side). A lossy decode
/// holds the VP8 planes instead, 1.5 B/px. 5 covers all of these with room to
/// spare. A *lossy* still with alpha is charged
/// [`WEBP_STILL_ALPHA_SCRATCH_BYTES_PER_PIXEL`].
const WEBP_STILL_SCRATCH_BYTES_PER_PIXEL: u64 = 5;

/// Extra bytes per pixel a **lossy still WebP with alpha** (`Rgba8`, 4 B/px
/// output) holds on top of its output buffer. A lossless still with alpha is
/// charged [`WEBP_STILL_SCRATCH_BYTES_PER_PIXEL`].
///
/// In the lossy-with-`ALPH` path the decoded VP8 frame stays alive while the
/// output and the alpha are produced (`image-webp` 0.2.4 `src/decoder.rs`,
/// `read_image`: `Vp8Decoder::decode_frame` .. `read_alpha_chunk`):
///
/// - the VP8 Y/U/V planes, 1.5 B/px (sized from the bitstream header, which
///   `ensure_vp8_matches_enclosing_canvas` holds to the canvas);
/// - `read_alpha_chunk`'s lossless branch, a 4 B/px RGBA buffer plus a 1 B/px
///   green plane.
///
/// 1.5 + 4 + 1 = 6.5 for those buffers alone. The alpha plane may also carry
/// lossless transforms (predictor, colour), whose data the buffers above do not
/// include, and the planes are rounded up to whole macroblocks. Measured on
/// real and crafted files (`tests/webp_alloc_budget.rs`): 10.5 B/px in total
/// for a plain alpha plane and 11.02 B/px for one with predictor and colour
/// transforms (2469 px per side). 8 leaves 12 B/px charged, about 9% above the
/// worst measured. That is a measured margin, not a proven bound: the earlier 5
/// was derived for the lossless branch alone (9 B/px in total) and 7 (11 in
/// total) was exceeded by the transforms case.
const WEBP_STILL_ALPHA_SCRATCH_BYTES_PER_PIXEL: u64 = 8;

/// Bytes charged per byte of the largest `VP8 ` bitstream in the file, on top
/// of the per-pixel charge.
///
/// `image-webp` 0.2.4 `vp8.rs` `init_partitions` reads the rest of the chunk
/// into a `Vec` with `read_to_end` and then copies it into the buffer the
/// bit reader owns, so a `VP8 ` chunk of any size, whatever the canvas, is held
/// two to three times over while it decodes. A per-pixel charge cannot see
/// that: a 2048x2048 file padded to 19 MB inside its `VP8 ` chunk was charged
/// 33.5 MB and decoded at 71.4 MB. Measured over chunks from 100 KB to 19 MB,
/// including sizes just above a power of two: 3.00 times the chunk at worst
/// in the decode itself (`tests/webp_alloc_budget.rs`). The validator also
/// holds an owned copy of the input while it decodes, as the JPEG branch
/// below charges: 1 more, 4 in all. 5 leaves a quarter above that; it is a
/// measured margin, not a proven bound.
const WEBP_VP8_INPUT_BYTES_MULTIPLIER: u64 = 5;

/// Extra bytes per pixel an **animated** WebP decode holds on top of its
/// output buffer, covering the worst case across alpha and non-alpha shapes.
///
/// While one frame is produced, these full-canvas buffers overlap
/// (`image-webp` 0.2.4 `src/decoder.rs` `read_frame`, and `image` 0.25.10
/// `src/codecs/webp/decoder.rs` `into_frames`):
///
/// - the decoded frame buffer, 4 B/px;
/// - for an alpha frame, `read_alpha_chunk`'s lossless branch adds a 4 B/px
///   RGBA buffer plus a 1 B/px green plane;
/// - the persistent composition canvas, always 4 B/px, allocated lazily on the
///   first frame;
/// - the adapter's per-frame `RgbImage` and the `RgbaImage` it converts into —
///   3 + 4 B/px, of which the 3 are already covered by the output charge.
///
/// Worst case (alpha): 4 + 4 + 1 + 4 + 4 = 17 B/px beyond the output buffer.
const WEBP_ANIMATED_SCRATCH_BYTES_PER_PIXEL: u64 = 17;

/// Extra bytes per pixel a **GIF** decode holds on top of the frame buffer it
/// yields.
///
/// `image` 0.25.10's frame iterator (`src/codecs/gif.rs`) allocates a
/// persistent full-canvas `non_disposed_frame` (RGBA8, 4 B/px) through
/// `limits.reserve_buffer` before the first frame and keeps it for the whole
/// animation, blending each frame against it. It is live at the same time as
/// the frame buffer the iterator returns.
///
/// A frame that does not cover the whole canvas costs one buffer more. The
/// iterator decodes the sub-rectangle into `frame_buffer`, and when that frame
/// is not the full canvas at the origin it allocates a *second*, full-canvas
/// `image_buffer` to composite into while `frame_buffer` and
/// `non_disposed_frame` are both still live (`src/codecs/gif.rs:388-415`). The
/// returned `Frame` is the composited full canvas in either branch, so the
/// sub-rectangle is invisible from the outside and the two branches cannot be
/// told apart after the fact.
///
/// The bound is therefore the worst branch: the persistent canvas plus a
/// temporary sub-rectangle of at most one canvas, on top of the returned frame.
/// Charging 4 B/px would only cover the full-frame branch and would
/// under-account every partial-frame GIF.
///
/// Every GIF reaching validation is routed through the animation path, so this
/// applies to single-frame GIFs too.
const GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL: u64 = 8;

/// Extra bytes per pixel an **APNG** decode holds on top of the frame buffer it
/// yields, covering the worst-case color type accepted by
/// [`ApngDecoder::animatable_color_type`].
///
/// `image` 0.25.10's `ApngDecoder` (`src/codecs/png.rs`) keeps two persistent
/// RGBA8 canvases, `current` and `previous`, live across the animation
/// (4 B/px each). While each frame is composited, it also reads a raw frame
/// buffer and converts it to RGBA8 before blending it into `current`:
///
/// - `Rgba8`: raw `buffer` and `source` are the same allocation (from_raw);
///   no extra bytes beyond the two persistent canvases.
/// - `L8`:   raw = 1 B/px, source = 4 B/px; both live during conversion.
/// - `La8`:  raw = 2 B/px, source = 4 B/px.
/// - `Rgb8`: raw = 3 B/px, source = 4 B/px — the worst case.
///
/// The per-frame peak beyond the returned frame is therefore:
///   `current(4) + previous(4) + raw(3) + source(4) = 15 B/px`
/// while the returned `Frame` (`current.clone()`) provides only 4 B/px.
/// Scratch = 15 - output(4) = 11 for `Rgba8`, rising to 11 for `Rgb8` when
/// `total_bytes()` returns 3 B/px.  The conservative value covering all
/// accepted types is **12 B/px** (15 peak − 3 min output).
const APNG_SCRATCH_BYTES_PER_PIXEL: u64 = 12;

/// `zune-jpeg` keeps a full padded coefficient plane for progressive images
/// and for sequential images whose first scan does not contain every
/// component, so the projection must account for those planes before admitting
/// a decode. A sequential image whose first scan contains every component is
/// decoded one MCU row at a time and never allocates them
/// (`all_components_in_first_scan` in zune-jpeg 0.5.17 `src/mcu.rs`).
/// Progressive planes hold signed 16-bit coefficients
/// (`JPEG_PROGRESSIVE_COEFFICIENT_BYTES`); sequential planes hold 32-bit ones
/// (`baseline_coefficients`, `Layout::array::<i32>` in `src/mcu.rs`). The
/// row-sized buffers both paths use are covered by the additional scratch
/// factor in [`jpeg_auxiliary_allocation`].
const JPEG_PROGRESSIVE_COEFFICIENT_BYTES: u64 = 2;
const JPEG_SEQUENTIAL_COEFFICIENT_BYTES: u64 = 4;
/// Bytes per sample of one padded i16 row, the unit the row scratch below is
/// charged in. The row buffers did not change with the coefficient planes.
const JPEG_ROW_BYTES_PER_SAMPLE: u64 = 2;
// The largest upsampling ratio accepted by zune-jpeg is 4x4. Charging 32
// copies of one padded coefficient row covers the row/row_up, upsample
// destination and conversion scratch vectors even for that shape.
const JPEG_SCRATCH_ROWS_MULTIPLIER: u64 = 32;
/// zune-jpeg 0.5.17 reads every marker body into one scratch buffer
/// (`with_marker_body` in `src/headers.rs`) and keeps its capacity for the rest
/// of the decode. `Vec::resize` grows it to at most twice its previous
/// capacity, so it ends below two maximal segments, and the old buffer is live
/// while it grows: three maximal segments bound it.
const JPEG_MARKER_BODY_SCRATCH_BYTES: u64 = 3 * u16::MAX as u64;

/// Frame markers zune-jpeg 0.5.17's `Marker::from_u8` maps to `SOF(n)`. Only
/// SOF0, SOF1 and SOF2 are projected; the rest (lossless, arithmetic, and the
/// hierarchical types) either fail to decode or take the malformed-header
/// fallback, and any of them before the first scan is a second frame header,
/// which zune-jpeg rejects.
fn is_zune_jpeg_frame_marker(marker: u8) -> bool {
    matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf)
}

#[derive(Debug, Clone, Copy)]
struct JpegComponentSampling {
    id: u8,
    horizontal: u8,
    vertical: u8,
}

/// Header information needed to conservatively project zune-jpeg's
/// coefficient allocation. This parser only walks marker lengths, SOF, and the
/// first SOS header; entropy-coded data is never touched.
#[derive(Debug)]
struct JpegFrameHeader {
    width: u32,
    height: u32,
    components: Vec<JpegComponentSampling>,
    /// SOF2, whose coefficient planes are narrower than a sequential frame's.
    progressive: bool,
    /// The frame is sequential (SOF0/SOF1) and its first scan names every
    /// frame component, so zune-jpeg decodes MCU rows straight to pixels
    /// without full-image coefficient planes. `false` whenever that cannot be
    /// established, which keeps the coefficient charge.
    first_scan_decodes_rows: bool,
}

/// What the projection finds between a frame header and the first scan.
enum JpegFirstScan {
    /// A well-formed first SOS that names every frame component.
    CoversFrame,
    /// A first SOS that omits a component, or anything the walk cannot
    /// classify; the coefficient charge stays.
    Unclassified,
    /// Another frame header before the first scan. zune-jpeg rejects a second
    /// frame header, and the projection does not classify a frame whose header
    /// is ambiguous.
    AnotherFrame,
}

/// Walks the markers before the first scan the way zune-jpeg 0.5.17 does.
/// Every segment it accepts consumes exactly its declared length
/// (`with_marker_body` in `src/headers.rs`).
/// `jpeg_projection_matches_locked_decoder_version` guards the decoder version
/// modeled by these walks.
fn jpeg_frame_header(bytes: &[u8]) -> Option<JpegFrameHeader> {
    if bytes.get(..2) != Some(&[0xff, 0xd8]) {
        return None;
    }

    let mut offset = 2usize;
    while offset < bytes.len() {
        if bytes.get(offset) != Some(&0xff) {
            return None;
        }
        while bytes.get(offset) == Some(&0xff) {
            offset += 1;
        }
        let marker = *bytes.get(offset)?;
        offset += 1;

        // FF00 is byte stuffing and is equivalent to what zune-jpeg skips in
        // its non-strict header parser. The other no-length markers (TEM,
        // restart, SOI, and EOI) are handled differently by that decoder and
        // can change where it finds the real frame header. Refuse them here
        // instead of allowing the projection to under-account a later SOF.
        if marker == 0 {
            continue;
        }
        if marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            return None;
        }

        let length_bytes = bytes.get(offset..offset + 2)?;
        let segment_len = usize::from(u16::from_be_bytes([length_bytes[0], length_bytes[1]]));
        if segment_len < 2 {
            return None;
        }
        let payload_start = offset + 2;
        let payload_end = payload_start.checked_add(segment_len - 2)?;
        let payload = bytes.get(payload_start..payload_end)?;

        if is_zune_jpeg_frame_marker(marker) && !matches!(marker, 0xc0..=0xc2) {
            return None;
        }
        if matches!(marker, 0xc0..=0xc2) {
            if payload.len() < 6 {
                return None;
            }
            let component_count = usize::from(payload[5]);
            let components_end = 6usize.checked_add(component_count.checked_mul(3)?)?;
            if component_count == 0 || components_end > payload.len() {
                return None;
            }

            let mut components = Vec::with_capacity(component_count);
            for component in payload[6..components_end].as_chunks::<3>().0 {
                let sampling = component[1];
                let horizontal = sampling >> 4;
                let vertical = sampling & 0x0f;
                if horizontal == 0 || vertical == 0 {
                    return None;
                }
                components.push(JpegComponentSampling {
                    id: component[0],
                    horizontal,
                    vertical,
                });
            }

            let progressive = marker == 0xc2;
            let first_scan_decodes_rows = match jpeg_first_scan(bytes, payload_end, &components) {
                Some(JpegFirstScan::AnotherFrame) => return None,
                Some(JpegFirstScan::CoversFrame) => !progressive,
                Some(JpegFirstScan::Unclassified) | None => false,
            };

            return Some(JpegFrameHeader {
                width: u32::from_be_bytes([0, 0, payload[3], payload[4]]),
                height: u32::from_be_bytes([0, 0, payload[1], payload[2]]),
                components,
                progressive,
                first_scan_decodes_rows,
            });
        }

        offset = payload_end;
    }

    None
}

/// Walk from the end of the frame header to the first SOS with the same
/// marker rules as [`jpeg_frame_header`]. `None` means the stream ended or a
/// segment was truncated before a first scan was found.
fn jpeg_first_scan(
    bytes: &[u8],
    mut offset: usize,
    components: &[JpegComponentSampling],
) -> Option<JpegFirstScan> {
    loop {
        if bytes.get(offset) != Some(&0xff) {
            return Some(JpegFirstScan::Unclassified);
        }
        while bytes.get(offset) == Some(&0xff) {
            offset += 1;
        }
        let marker = *bytes.get(offset)?;
        offset += 1;

        if marker == 0 {
            continue;
        }
        if marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            return Some(JpegFirstScan::Unclassified);
        }
        if is_zune_jpeg_frame_marker(marker) {
            return Some(JpegFirstScan::AnotherFrame);
        }

        let length_bytes = bytes.get(offset..offset + 2)?;
        let segment_len = usize::from(u16::from_be_bytes([length_bytes[0], length_bytes[1]]));
        if segment_len < 2 {
            return Some(JpegFirstScan::Unclassified);
        }
        let payload_start = offset + 2;
        let payload_end = payload_start.checked_add(segment_len - 2)?;
        let payload = bytes.get(payload_start..payload_end)?;

        if marker == 0xda {
            // zune-jpeg's `parse_sos` accepts 1..=4 selectors, an SOS length
            // of exactly 6 + 2 * Ns, and only distinct IDs present in the
            // frame. It then decodes rows directly when Ns equals the frame's
            // component count.
            let Some((&count, selectors)) = payload.split_first() else {
                return Some(JpegFirstScan::Unclassified);
            };
            let count = usize::from(count);
            if !(1..=4).contains(&count) || payload.len() != 4 + 2 * count {
                return Some(JpegFirstScan::Unclassified);
            }
            let mut seen = Vec::with_capacity(count);
            for selector in selectors[..2 * count].as_chunks::<2>().0 {
                let id = selector[0];
                if seen.contains(&id) || !components.iter().any(|c| c.id == id) {
                    return Some(JpegFirstScan::Unclassified);
                }
                seen.push(id);
            }
            return Some(if count == components.len() {
                JpegFirstScan::CoversFrame
            } else {
                JpegFirstScan::Unclassified
            });
        }

        offset = payload_end;
    }
}

/// Allowance per metadata segment for the record zune-jpeg keeps for it, such
/// as an `ExtendedXmpSegment` (56 bytes plus a 32-byte GUID allocation) or an
/// `ICCChunk` (32 bytes), in a `Vec` whose capacity may have doubled.
const JPEG_METADATA_SEGMENT_OVERHEAD_BYTES: u64 = 192;

/// The marker context [`jpeg_retained_metadata_allocation`] is in, following
/// zune-jpeg 0.5.17. Which markers carry a length differs between them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JpegWalkContext {
    /// Before the first SOS (`decode_headers_internal`): every marker other
    /// than SOS and EOI is read with its length, including RST, SOI, and TEM,
    /// which reach the length-skipping default arm of `parse_marker_inner`.
    Headers,
    /// Entropy-coded data after an SOS, where restart markers carry no length.
    Scan,
    /// Markers after a scan. Sequential frames read every marker other than
    /// SOS and EOI with its length (`advance_to_next_sos`); progressive frames
    /// handle RST without one and the rest through `parse_marker_inner`.
    /// zune-jpeg 0.5.17 ends a sequential decode early in more cases, such as
    /// a restart or unknown marker after the final scan; see below.
    BetweenScans,
}

/// Upper bound on the metadata zune-jpeg 0.5.17 copies out of the stream and
/// keeps for the whole decode: EXIF, XMP, extended XMP, IPTC, ICC, MPF, and
/// gain-map payloads, all carried in APPn segments, wherever they appear
/// (zune-jpeg also parses markers between and after scans). Twice each payload
/// covers the retained copy and the buffer extended XMP is reassembled into
/// while its chunks are still held.
///
/// The walk follows zune-jpeg's marker handling in each [`JpegWalkContext`],
/// skipping each segment by the length zune-jpeg consumes, which is exactly
/// the declared length. Stuffed zeros and fill bytes are never markers, and
/// nothing after EOI is parsed. Where zune-jpeg stops early, on an error or a
/// marker that ends a baseline decode, the walk carries on, which can only
/// over-count.
///
/// After each scan of a sequential frame whose first scan omits a component,
/// zune-jpeg 0.5.17 reads the next marker through `advance_to_next_sos`, which
/// reads a restart marker the entropy decoder stopped on with a length. Whether
/// a restart marker in scan data carries a length then depends on where the
/// decoder is in the scan, which no walk can tell. For such frames, and for
/// frames [`jpeg_frame_header`] cannot classify, everything from the first
/// scan on is charged by [`jpeg_metadata_markers_from`] instead, without
/// trusting any segment length.
fn jpeg_retained_metadata_allocation(bytes: &[u8]) -> u64 {
    let lengths_after_first_scan_are_reliable = jpeg_frame_header(bytes)
        .is_some_and(|header| header.progressive || header.first_scan_decodes_rows);
    let mut total = 0u64;
    let mut offset = 2usize;
    let mut context = JpegWalkContext::Headers;
    let mut progressive = false;
    while let Some(found) = bytes
        .get(offset..)
        .and_then(|rest| rest.iter().position(|&byte| byte == 0xff))
    {
        let at = offset + found;
        let Some(&marker) = bytes.get(at + 1) else {
            break;
        };
        match marker {
            // A fill byte: any marker follows the last 0xFF.
            0xff => {
                offset = at + 1;
                continue;
            }
            // A stuffed zero is data in every context.
            0x00 => {
                offset = at + 2;
                continue;
            }
            // zune-jpeg stops at EOI after a scan and rejects one before it.
            0xd9 => break,
            _ => {}
        }
        let restart = (0xd0..=0xd7).contains(&marker);
        let lengthless = restart
            && match context {
                JpegWalkContext::Headers => false,
                JpegWalkContext::Scan => true,
                JpegWalkContext::BetweenScans => progressive,
            };
        if lengthless {
            offset = at + 2;
            continue;
        }
        let Some(length) = bytes.get(at + 2..at + 4) else {
            break;
        };
        let declared = usize::from(u16::from_be_bytes([length[0], length[1]]));
        if matches!(marker, 0xe0..=0xef | 0xfe) {
            let available = bytes.len().saturating_sub(at + 4);
            let payload = declared.saturating_sub(2).min(available) as u64;
            total = total
                .saturating_add(payload.saturating_mul(2))
                .saturating_add(JPEG_METADATA_SEGMENT_OVERHEAD_BYTES);
        }
        if context == JpegWalkContext::Headers && marker == 0xc2 {
            progressive = true;
        }
        // zune-jpeg skips `declared - 2` bytes after the length field. A
        // length below 2 is rejected in headers and read without a skip
        // between sequential scans.
        offset = at + 4 + declared.saturating_sub(2);
        if marker == 0xda && !lengths_after_first_scan_are_reliable {
            return total.saturating_add(jpeg_metadata_markers_from(bytes, offset));
        }
        context = match (marker, context) {
            (0xda, _) => JpegWalkContext::Scan,
            (_, JpegWalkContext::Headers) => JpegWalkContext::Headers,
            _ => JpegWalkContext::BetweenScans,
        };
    }
    total
}

/// Charges every APPn or COM marker from `offset` to the end of the input at
/// its declared size, the way [`jpeg_retained_metadata_allocation`] charges
/// one, without skipping any segment and without stopping at EOI, which a
/// segment zune-jpeg reads with a length can contain. Entropy-coded data
/// cannot contain these markers, so this only over-counts where other segment
/// bodies or data after the image contain such byte pairs; a split-scan file
/// with megabytes appended after it can be refused.
fn jpeg_metadata_markers_from(bytes: &[u8], offset: usize) -> u64 {
    let Some(rest) = bytes.get(offset..) else {
        return 0;
    };
    rest.windows(4)
        .enumerate()
        .filter(|(_, window)| window[0] == 0xff && matches!(window[1], 0xe0..=0xef | 0xfe))
        .map(|(at, window)| {
            let declared = usize::from(u16::from_be_bytes([window[2], window[3]]));
            let available = rest.len().saturating_sub(at + 4);
            (declared.saturating_sub(2).min(available) as u64)
                .saturating_mul(2)
                .saturating_add(JPEG_METADATA_SEGMENT_OVERHEAD_BYTES)
        })
        .fold(0u64, u64::saturating_add)
}

/// Conservative JPEG auxiliary allocation (coefficients plus row scratch),
/// derived from the SOF dimensions and sampling factors. The coefficient planes
/// are left out only when [`JpegFrameHeader::first_scan_decodes_rows`] shows
/// zune-jpeg will not allocate them. Returns `None` for a
/// malformed/unprojectable header; callers then use a worst-case fallback so
/// malformed input is refused rather than admitted cheaply.
fn jpeg_auxiliary_allocation(bytes: &[u8], width: u32, height: u32) -> Option<u64> {
    let header = jpeg_frame_header(bytes)?;
    let coefficient_bytes_per_sample = if header.progressive {
        JPEG_PROGRESSIVE_COEFFICIENT_BYTES
    } else {
        JPEG_SEQUENTIAL_COEFFICIENT_BYTES
    };
    let width = u64::from(width.max(header.width));
    let height = u64::from(height.max(header.height));
    let h_max = u64::from(header.components.iter().map(|c| c.horizontal).max()?);
    let v_max = u64::from(header.components.iter().map(|c| c.vertical).max()?);
    if h_max == 0 || v_max == 0 {
        return None;
    }

    let mcu_width = h_max.checked_mul(8)?;
    let mcu_height = v_max.checked_mul(8)?;
    let mcu_columns = width.checked_add(mcu_width - 1)?.checked_div(mcu_width)?;
    let mcu_rows = height
        .checked_add(mcu_height - 1)?
        .checked_div(mcu_height)?;

    let mut coefficient_bytes = 0u64;
    let mut row_bytes = 0u64;
    for component in &header.components {
        let horizontal = u64::from(component.horizontal);
        let vertical = u64::from(component.vertical);
        let blocks_x = mcu_columns.checked_mul(horizontal)?;
        let blocks_y = mcu_rows.checked_mul(vertical)?;
        let blocks = blocks_x.checked_mul(blocks_y)?;
        let component_bytes = blocks
            .checked_mul(64)?
            .checked_mul(coefficient_bytes_per_sample)?;
        coefficient_bytes = coefficient_bytes.checked_add(component_bytes)?;

        // Baseline decoding reuses a row, but its upsampling and conversion
        // vectors can overlap that row. Charging several rows is conservative
        // and keeps the bound independent of the selected output colorspace.
        let row = blocks_x
            .checked_mul(64)?
            .checked_mul(JPEG_ROW_BYTES_PER_SAMPLE)?;
        row_bytes = row_bytes.checked_add(row)?;
    }

    let row_scratch = row_bytes.checked_mul(JPEG_SCRATCH_ROWS_MULTIPLIER)?;
    if header.first_scan_decodes_rows {
        return Some(row_scratch);
    }
    coefficient_bytes.checked_add(row_scratch)
}

/// How each format's animation scratch splits between state the decoder keeps
/// for the whole animation and work it redoes for every frame.
///
/// [`GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL`], [`APNG_SCRATCH_BYTES_PER_PIXEL`],
/// and [`WEBP_ANIMATED_SCRATCH_BYTES_PER_PIXEL`] each bound the *simultaneous*
/// scratch while one frame is in flight, which is the right figure for the
/// per-image ceiling and for admission. They are the wrong figure for the
/// aggregate budget on their own, because they mix two different lifetimes:
/// some of those buffers are allocated once and live across the run, while the
/// rest are allocated and dropped on every iteration. Charging the whole
/// constant once undercounts an N-frame animation by roughly `N - 1` times the
/// recurring part.
///
/// `persistent` is charged once per animation; `per_frame` is charged for every
/// frame the decoder yields. Their sum is the original constant, so the
/// per-frame peak model is unchanged.
struct AnimationScratchModel {
    /// Buffers allocated once and kept alive for the whole animation.
    persistent: u64,
    /// Buffers re-allocated and dropped on every frame.
    per_frame: u64,
}

/// GIF: the persistent `non_disposed_frame` composition canvas (4 B/px) is
/// allocated once before the first frame; the partial-frame branch's temporary
/// sub-rectangle (up to 4 B/px) is allocated and dropped inside every
/// `next()` (`image` 0.25.10 `src/codecs/gif.rs:276-291`, `:326-341`,
/// `:388-415`).
const GIF_ANIMATION_SCRATCH_MODEL: AnimationScratchModel = AnimationScratchModel {
    persistent: 4,
    per_frame: 4,
};

/// APNG: `current` and `previous` (4 B/px each) persist across the animation.
///
/// The recurring term covers two buffers that are simultaneously live inside
/// every `mix_next_frame` (`src/codecs/png.rs:418-425`, `:456-479`): the raw
/// frame buffer sized from the source color type, and the RGBA `source` that
/// the conversion allocates from it. `from_raw` consumes the raw buffer and
/// `into_rgba8()` allocates a *new* 4 B/px buffer, and the raw allocation is
/// released only afterwards by `free_usize`, so both are held at once.
///
/// The worst accepted color type is `Rgb8`: raw 3 B/px + converted 4 B/px =
/// 7 B/px per frame. (`Rgba8` is cheaper — `from_raw` reuses the buffer with no
/// conversion — and `L8`/`La8` allocate smaller raw buffers, so 7 bounds them
/// all.)
const APNG_SCRATCH_MODEL: AnimationScratchModel = AnimationScratchModel {
    persistent: 8,
    per_frame: 7,
};

/// Animated WebP: only the composition canvas (4 B/px) persists; the decoded
/// frame, alpha planes, and the adapter's conversion buffers are per-frame
/// (`image-webp` 0.2.4 `src/decoder.rs` `read_frame`, `image` 0.25.10
/// `src/codecs/webp/decoder.rs:127-148`).
const WEBP_ANIMATED_SCRATCH_MODEL: AnimationScratchModel = AnimationScratchModel {
    persistent: 4,
    per_frame: 13,
};

/// Worst-case peak decode allocation for one canvas, derived from the header
/// alone. Reading the header does not decode pixels, so this is cheap enough
/// to run before the budget check — which is the point: an image whose decode
/// cannot fit the remaining budget is refused without ever being decoded.
///
/// This must bound the decoder's *peak*, not a nominal RGBA canvas. Two ways
/// the two differ, both of which a `width * height * 4` estimate misses:
///
/// - **Output width.** `DynamicImage::from_decoder` sizes its buffer from the
///   decoder's own `ColorType`, so a 16-bit PNG needs 6 (`Rgb16`) or 8
///   (`Rgba16`) bytes per pixel, not 4 — and a still WebP needs only 3
///   (`Rgb8`). `ImageDecoder::total_bytes` is exactly that allocation, so it is
///   used directly rather than re-derived.
/// - **Temporaries.** WebP decoding holds scratch buffers alongside the output;
///   see [`WEBP_STILL_SCRATCH_BYTES_PER_PIXEL`],
///   [`WEBP_STILL_ALPHA_SCRATCH_BYTES_PER_PIXEL`] and
///   [`WEBP_ANIMATED_SCRATCH_BYTES_PER_PIXEL`] for the per-shape derivation,
///   and [`WEBP_VP8_INPUT_BYTES_MULTIPLIER`] for the term in the size of a
///   lossy bitstream, which no pixel count bounds.
///   No other supported format allocates a full-canvas temporary beyond the
///   buffer `total_bytes` already describes.
///
/// A header that cannot be parsed is reported as corrupt here rather than
/// charged against the budget; the same payload would fail the decode anyway.
fn projected_allocation(source: &str, mime: &str, bytes: &[u8]) -> anyhow::Result<u64> {
    let format = image_format_for_mime(source, mime)?;
    if format == image::ImageFormat::WebP {
        ensure_vp8_matches_enclosing_canvas(source, mime, bytes)?;
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODED_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODED_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODED_IMAGE_ALLOC_BYTES);

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.set_format(format);
    reader.limits(limits);

    let corrupt = |error: image::ImageError| MultimodalError::CorruptImage {
        input: source.to_string(),
        mime: mime.to_string(),
        reason: error.to_string(),
    };

    // Header-only: this parses IHDR / RIFF chunk headers / the GIF screen
    // descriptor, it does not decode pixels.
    let decoder = reader.into_decoder().map_err(corrupt)?;
    let (width, height) = image::ImageDecoder::dimensions(&decoder);
    let output = image::ImageDecoder::total_bytes(&decoder);

    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let scratch = match format {
        image::ImageFormat::WebP => {
            // `has_animation` is not on the `ImageDecoder` trait, so the shape
            // is read from the concrete decoder. Constructing it walks the RIFF
            // chunk table (and, for `ANMF`, its 16-byte frame headers); it
            // decodes no pixels. A payload whose header cannot be read at all
            // is charged the animated bound rather than the smaller one, so a
            // malformed file is refused instead of admitted cheaply — the
            // decode below would reject it in any case.
            let animated = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes))
                .map(|decoder| decoder.has_animation())
                .unwrap_or(true);
            let (has_lossy_chunk, largest_vp8_chunk) = webp_vp8_chunks(bytes);
            let scratch_per_pixel = if animated {
                WEBP_ANIMATED_SCRATCH_BYTES_PER_PIXEL
            } else if image::ImageDecoder::color_type(&decoder).has_alpha() && has_lossy_chunk {
                WEBP_STILL_ALPHA_SCRATCH_BYTES_PER_PIXEL
            } else {
                WEBP_STILL_SCRATCH_BYTES_PER_PIXEL
            };
            pixels
                .saturating_mul(scratch_per_pixel)
                .saturating_add(largest_vp8_chunk.saturating_mul(WEBP_VP8_INPUT_BYTES_MULTIPLIER))
        }
        image::ImageFormat::Gif => {
            // Every GIF is validated through the animation path, where the
            // iterator holds a persistent composition canvas alongside the
            // frame buffer it yields. See
            // [`GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL`].
            pixels.saturating_mul(GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL)
        }
        image::ImageFormat::Png => {
            // Only an APNG takes the animation path and pays for the two
            // persistent canvases; a still PNG decodes straight into one
            // buffer that `total_bytes` already covers. `is_apng` re-reads the
            // chunk sequence looking for `acTL`; it decodes no pixels. A
            // header that cannot be read is charged the animated bound, so a
            // malformed payload is refused rather than admitted cheaply — the
            // decode below would reject it in any case.
            //
            // APNGs that use `DisposeOp::Background` are assigned a projection
            // above `MAX_DECODED_IMAGE_ALLOC_BYTES` so the per-image ceiling
            // refuses them before any decoder is constructed. See
            // `apng_uses_background_disposal` for why that path cannot be
            // modelled: the disposal snapshot is an unmetered allocation inside
            // the decoder, invisible to `Limits`, and can be a multiple of the
            // canvas for a full-region frame.
            let is_apng = image::codecs::png::PngDecoder::new(std::io::Cursor::new(bytes))
                .and_then(|decoder| decoder.is_apng())
                .unwrap_or(true);
            if is_apng {
                if apng_uses_background_disposal(bytes) {
                    // Return a value guaranteed to exceed the per-image cap,
                    // triggering `per_image_cap_refusal` before any decode.
                    MAX_DECODED_IMAGE_ALLOC_BYTES.saturating_add(1)
                } else {
                    pixels.saturating_mul(APNG_SCRATCH_BYTES_PER_PIXEL)
                }
            } else {
                0
            }
        }
        image::ImageFormat::Jpeg => {
            // zune-jpeg's full-image coefficient planes are not visible via
            // `ImageDecoder::total_bytes`. Use the SOF-derived bound, falling
            // back to a deliberately expensive estimate when a header cannot
            // be projected. The fallback is reached for malformed input that
            // will fail full decode anyway, and for frame types the walk does
            // not model, such as lossless JPEG, which zune-jpeg 0.5.17 decodes;
            // it over-charges those so they cannot sneak past the pre-decode
            // per-image cap. On every path two copies of the encoded input are
            // live for the decode: the owned buffer
            // `validate_image_content_with_projection` moves into the blocking
            // task, and the `Vec` `image`'s JPEG adapter reads that buffer into.
            // The decoder's retained metadata and its marker-body scratch are
            // live alongside them.
            //
            // zune-jpeg 0.5.17 accepts a frame height of 0, to be defined by a
            // later DNL marker, so no header bounds that decode. Refuse it, as
            // earlier versions did by rejecting the frame.
            if height == 0 {
                return Ok(MAX_DECODED_IMAGE_ALLOC_BYTES.saturating_add(1));
            }
            jpeg_auxiliary_allocation(bytes, width, height)
                .unwrap_or_else(|| {
                    pixels
                        .saturating_mul(8)
                        .saturating_add(u64::from(width).saturating_mul(64).saturating_mul(8))
                })
                .saturating_add((bytes.len() as u64).saturating_mul(2))
                .saturating_add(jpeg_retained_metadata_allocation(bytes))
                .saturating_add(JPEG_MARKER_BODY_SCRATCH_BYTES)
        }
        _ => 0,
    };

    Ok(output.saturating_add(scratch))
}

/// `dispose_op` value in an APNG `fcTL` chunk meaning "clear the frame's region
/// to fully transparent black before compositing the next frame".
///
/// `image` 0.25.10 implements this by snapshotting the whole disposal region
/// into a `Vec` before clearing it — see [`apng_uses_background_disposal`].
const APNG_DISPOSE_OP_BACKGROUND: u8 = 1;

/// Whether any `fcTL` chunk in `bytes` requests background disposal.
///
/// `ApngDecoder::mix_next_frame` handles `DisposeOp::Background` by collecting
/// the entire disposal region before clearing it
/// (`image-0.25.10/src/codecs/png.rs:385-401`):
///
/// ```ignore
/// let pixels: Vec<_> = region_current.pixels().collect();
/// ```
///
/// That `Vec<(u32, u32, Rgba<u8>)>` is 12 bytes per region pixel and is **not**
/// preceded by any `Limits::reserve*` call, so it is invisible to both the
/// decoder's own allocation cap and to this module's accounting. For a
/// full-canvas region it is three times the canvas itself, which is enough to
/// carry an image whose header projection sits under the per-image ceiling well
/// past it once decoding starts.
///
/// The other two disposal modes are bounded: `None` only clones between the two
/// canvases already accounted for, and `Previous` copies a sub-image back, both
/// without a per-pixel collection. Rejecting only `Background` therefore closes
/// the untracked allocation without refusing ordinary animations — inflating the
/// scratch bound instead would have to assume the worst case for *every* APNG
/// and would reject valid images that never take this branch.
///
/// The scan is header-only: `fcTL` is a fixed 26-byte payload and `dispose_op`
/// is its 25th byte, so no pixel data is touched. A stream that cannot be walked
/// is reported as *not* using background disposal; it is malformed and the
/// decode that follows rejects it on its own terms.
fn apng_uses_background_disposal(bytes: &[u8]) -> bool {
    const PNG_SIGNATURE_LEN: usize = 8;
    const CHUNK_HEADER_LEN: usize = 8; // 4-byte length + 4-byte type
    const CHUNK_CRC_LEN: usize = 4;
    const FCTL_PAYLOAD_LEN: usize = 26;
    const FCTL_DISPOSE_OP_OFFSET: usize = 24;

    let mut offset = PNG_SIGNATURE_LEN;
    while offset + CHUNK_HEADER_LEN + CHUNK_CRC_LEN <= bytes.len() {
        let Ok(length_bytes) = <[u8; 4]>::try_from(&bytes[offset..offset + 4]) else {
            return false;
        };
        let length = u32::from_be_bytes(length_bytes) as usize;
        let kind = &bytes[offset + 4..offset + CHUNK_HEADER_LEN];
        let payload_start = offset + CHUNK_HEADER_LEN;
        let Some(chunk_end) = payload_start
            .checked_add(length)
            .and_then(|end| end.checked_add(CHUNK_CRC_LEN))
        else {
            return false;
        };
        if chunk_end > bytes.len() {
            return false;
        }

        if kind == b"fcTL"
            && length == FCTL_PAYLOAD_LEN
            && bytes[payload_start + FCTL_DISPOSE_OP_OFFSET] == APNG_DISPOSE_OP_BACKGROUND
        {
            return true;
        }

        offset = chunk_end;
    }

    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageValidationFailureKind {
    InvalidImage,
    /// Refused by a header-only check before any decoder could allocate, so no
    /// decode work was performed and nothing should be charged.
    RefusedBeforeDecode,
    AggregateBudgetExhausted,
}

#[derive(Debug)]
struct ImageValidationFailure {
    error: anyhow::Error,
    consumed_allocation: u64,
    kind: ImageValidationFailureKind,
}

fn invalid_image_failure(
    source: &str,
    mime: &str,
    reason: String,
    consumed_allocation: u64,
) -> ImageValidationFailure {
    ImageValidationFailure {
        error: MultimodalError::CorruptImage {
            input: source.to_string(),
            mime: mime.to_string(),
            reason,
        }
        .into(),
        consumed_allocation,
        kind: ImageValidationFailureKind::InvalidImage,
    }
}

fn aggregate_budget_failure(
    source: &str,
    mime: &str,
    consumed_allocation: u64,
) -> ImageValidationFailure {
    ImageValidationFailure {
        error: MultimodalError::CorruptImage {
            input: source.to_string(),
            mime: mime.to_string(),
            reason: "aggregate decode budget exhausted".to_string(),
        }
        .into(),
        consumed_allocation,
        kind: ImageValidationFailureKind::AggregateBudgetExhausted,
    }
}

/// Classify a header projection that exceeds the independent per-image
/// allocation ceiling.
///
/// This ceiling is the *image's own* limit, unrelated to the shared per-call
/// allowance: the refusal happens before any decoder is constructed, so no
/// pixel work is performed and nothing may be charged. Callers must consult
/// this before the aggregate-budget gate — a projection that exceeds both
/// ceilings belongs to this one, and reporting it as aggregate exhaustion would
/// close the shared allowance for siblings that never got to decode.
fn per_image_cap_refusal(
    source: &str,
    mime: &str,
    projected_allocation: u64,
) -> Option<ImageValidationFailure> {
    if projected_allocation < MAX_DECODED_IMAGE_ALLOC_BYTES {
        return None;
    }

    Some(ImageValidationFailure {
        error: MultimodalError::CorruptImage {
            input: source.to_string(),
            mime: mime.to_string(),
            reason: format!(
                "decoded canvas of {projected_allocation} bytes exceeds per-image limit of \
                 {MAX_DECODED_IMAGE_ALLOC_BYTES} bytes"
            ),
        }
        .into(),
        consumed_allocation: 0,
        kind: ImageValidationFailureKind::RefusedBeforeDecode,
    })
}

/// Reads a little-endian 24-bit integer, the width of a `VP8X`/`ANMF` dimension.
fn le_u24(bytes: &[u8]) -> u32 {
    u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16)
}

/// Splits RIFF-style chunk data into `(fourcc, payload, declared_size)` triples.
///
/// A payload that runs past the end of `data` is returned truncated, and a
/// trailing fragment too short for a chunk header ends the walk. Sizes are
/// stepped over rounded up to even, as `image-webp`'s chunk scan does; the
/// declared (unrounded) size is returned so a caller can see odd ones.
fn riff_chunks(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8], usize)> {
    let mut offset = 0usize;
    std::iter::from_fn(move || {
        let header = data.get(offset..offset.checked_add(8)?)?;
        let fourcc = [header[0], header[1], header[2], header[3]];
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let start = offset + 8;
        let end = start.saturating_add(size).min(data.len());
        offset = start.saturating_add(size).saturating_add(size & 1);
        Some((fourcc, &data[start..end], size))
    })
}

/// Refuses a lossy `VP8` bitstream whose own header declares dimensions other
/// than the `VP8X` canvas or `ANMF` frame rectangle that encloses it.
///
/// [`projected_allocation`] charges the canvas the container declares, but
/// `image-webp` 0.2.4 sizes the VP8 frame planes from the bitstream header
/// (`vp8.rs`, `read_frame_header`: `ybuf`/`ubuf`/`vbuf`) and compares that
/// header with the canvas only after decoding the frame, or not at all for the
/// frame that follows an `ALPH` sub-chunk (`decoder.rs`, `read_image` and
/// `read_frame`). Those are the three places the crate calls
/// `Vp8Decoder::decode_frame`; this walk covers each. A small canvas around a
/// 16383x16383 header therefore passes the projection and still asks the
/// decoder for roughly 384 MiB of planes. This rejects such a file before any
/// decoder is constructed.
///
/// `VP8L` needs no such check: `LosslessDecoder::decode_frame` compares its
/// header with the expected size before it allocates anything of its own. A
/// bare `VP8` or `VP8L` file has no enclosing canvas to disagree with, and any
/// other first chunk is rejected by the decoder before it allocates.
///
/// Every `VP8` chunk this walk reaches is checked, not only the one the decoder
/// would use, and an `ANMF` chunk of odd size is refused (see the comment at
/// that check). The walk is a superset of what the decoder reads: it ignores
/// the RIFF size and follows the padded chunk sizes the decoder also uses. A
/// structure it cannot read, such as a canvas chunk too short to hold its
/// dimensions, is refused rather than admitted.
fn ensure_vp8_matches_enclosing_canvas(
    source: &str,
    mime: &str,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let refuse = |reason: String| -> anyhow::Result<()> {
        Err(MultimodalError::CorruptImage {
            input: source.to_string(),
            mime: mime.to_string(),
            reason,
        }
        .into())
    };
    // `VP8` payload: 3-byte frame tag, 3-byte start code, then 14-bit width
    // and height each in the low bits of a little-endian u16.
    let vp8_dimensions = |payload: &[u8]| -> Option<(u32, u32)> {
        let header = payload.get(6..10)?;
        Some((
            u32::from(u16::from_le_bytes([header[0], header[1]]) & 0x3FFF),
            u32::from(u16::from_le_bytes([header[2], header[3]]) & 0x3FFF),
        ))
    };
    let check = |what: &str, payload: &[u8], expected: (u32, u32)| -> anyhow::Result<()> {
        match vp8_dimensions(payload) {
            Some(actual) if actual == expected => Ok(()),
            Some((width, height)) => refuse(format!(
                "VP8 bitstream declares {width}x{height} inside a {}x{} {what}",
                expected.0, expected.1
            )),
            None => refuse(format!("VP8 bitstream header is truncated inside a {what}")),
        }
    };

    let Some(body) = bytes
        .get(12..)
        .filter(|_| bytes.starts_with(b"RIFF") && bytes[8..12] == *b"WEBP")
    else {
        return refuse("not a RIFF/WEBP container".to_string());
    };
    let mut chunks = riff_chunks(body).peekable();
    let Some((b"VP8X", vp8x)) = chunks.peek().map(|(fourcc, payload, _)| (fourcc, *payload)) else {
        return Ok(());
    };
    let Some(canvas) = vp8x.get(4..10) else {
        return refuse("VP8X chunk is too short to hold the canvas size".to_string());
    };
    let canvas = (le_u24(&canvas[..3]) + 1, le_u24(&canvas[3..]) + 1);

    for (fourcc, payload, declared_size) in chunks {
        match &fourcc {
            b"VP8 " => check("VP8X canvas", payload, canvas)?,
            b"ANMF" => {
                // `read_frame` advances to the next frame by the unrounded
                // `ANMF` size (`next_frame_start += anmf_size + 8`) while
                // `read_data` and this walk step over the padding byte. With an
                // odd size the decoder's next frame starts one byte before the
                // chunk this walk sees next, so a frame could be read from
                // bytes this walk files under another chunk. A well-formed
                // `ANMF` is always even, because its sub-chunks are padded.
                if declared_size % 2 == 1 {
                    return refuse("ANMF chunk has an odd size".to_string());
                }
                let Some(rect) = payload.get(6..12) else {
                    return refuse("ANMF chunk is too short to hold the frame size".to_string());
                };
                let frame = (le_u24(&rect[..3]) + 1, le_u24(&rect[3..]) + 1);
                // `read_frame` VP8-decodes the first sub-chunk when it is named
                // `VP8 ` and, when it is `ALPH`, the sub-chunk after it
                // whatever that one is called (`decoder.rs`, the `VP8` and
                // `ALPH` arms). Check both, so a differently named chunk after
                // an `ALPH` cannot carry a VP8 header past the walk.
                let mut after_alpha = false;
                for (sub_fourcc, sub_payload, _) in
                    riff_chunks(payload.get(16..).unwrap_or_default())
                {
                    if after_alpha || &sub_fourcc == b"VP8 " {
                        check("ANMF frame", sub_payload, frame)?;
                    }
                    after_alpha = &sub_fourcc == b"ALPH";
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// What the projection needs to know about the `VP8 ` bitstreams in a WebP:
/// whether a top-level `VP8 ` chunk exists (a lossy still; a lossless one has
/// `VP8L`), and the size of the largest `VP8 ` payload the decoder could be
/// handed, which is the top-level ones and the sub-chunks of an `ANMF` that
/// `read_frame` decodes as VP8 (named `VP8 `, or following an `ALPH` whatever
/// its name).
///
/// It walks the same chunks as [`ensure_vp8_matches_enclosing_canvas`], and
/// that walk is a superset of what the decoder reads. Both answers therefore
/// err towards the larger charge: a `VP8 ` chunk the decoder would never reach
/// still counts. The payload is what is present in the file, not the declared
/// size, because that is what the decoder can read.
fn webp_vp8_chunks(bytes: &[u8]) -> (bool, u64) {
    let Some(body) = bytes.get(12..) else {
        return (false, 0);
    };
    let (mut has_lossy_chunk, mut largest) = (false, 0usize);
    for (fourcc, payload, _) in riff_chunks(body) {
        match &fourcc {
            b"VP8 " => {
                has_lossy_chunk = true;
                largest = largest.max(payload.len());
            }
            b"ANMF" => {
                let mut after_alpha = false;
                for (sub_fourcc, sub_payload, _) in
                    riff_chunks(payload.get(16..).unwrap_or_default())
                {
                    if after_alpha || &sub_fourcc == b"VP8 " {
                        largest = largest.max(sub_payload.len());
                    }
                    after_alpha = &sub_fourcc == b"ALPH";
                }
            }
            _ => {}
        }
    }
    (has_lossy_chunk, largest as u64)
}

/// Header-only per-image gate for callers that decode untrusted image bytes
/// outside [`prepare_messages_for_provider`], such as channel ingestion.
///
/// Runs the same `projected_allocation` and `per_image_cap_refusal` pair the
/// validator applies to the encoded bytes before it constructs a decoder, so
/// an image gets the same verdict whether it is decoded here or reaches the
/// validator unconverted. The projection is the decode peak (output plus the
/// decoder's scratch). A caller that re-encodes the result hands the validator
/// a different image, judged on its own smaller cost, so this can refuse an
/// image whose re-encoding the validator would admit.
///
/// `image::Limits` is not a substitute: `WebPDecoder` (image 0.25.10) does not
/// enforce `max_alloc`, and neither `Limits` nor `ImageReader::decode` sees the
/// decoder's scratch buffers. Nothing is decoded and no pixel buffer is allocated.
///
/// `mime` must be one of the supported image MIME types. A header that cannot
/// be read is an error, as is a projection at or above the per-image cap.
pub fn ensure_decode_within_per_image_cap(
    source: &str,
    mime: &str,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let projected = projected_allocation(source, mime, bytes)?;
    match per_image_cap_refusal(source, mime, projected) {
        Some(failure) => Err(failure.error),
        None => Ok(()),
    }
}

fn image_error_failure(
    source: &str,
    mime: &str,
    error: image::ImageError,
    consumed_allocation: u64,
    budget_cap: u64,
) -> ImageValidationFailure {
    let allocation_limit_hit = matches!(
        &error,
        image::ImageError::Limits(limit)
            if matches!(
                limit.kind(),
                image::error::LimitErrorKind::InsufficientMemory
            )
    );

    // When the caller's remaining budget is the tighter allocation cap, an
    // allocator-limit error is a real aggregate-budget exhaustion. Otherwise
    // it is this image hitting the independent per-image safety cap and must
    // not discard unrelated siblings.
    if allocation_limit_hit && budget_cap <= MAX_DECODED_IMAGE_ALLOC_BYTES {
        aggregate_budget_failure(source, mime, consumed_allocation)
    } else {
        invalid_image_failure(source, mime, error.to_string(), consumed_allocation)
    }
}

/// Validate every frame of an animation under the per-image and caller budgets.
///
/// Returns the charge for the caller's aggregate budget: the larger of the
/// cumulative frame work (every frame buffer the decoder produced, plus the
/// state it holds across the whole animation) and the largest single-frame
/// peak. Animation decoders retain full-canvas state that never appears in a
/// returned `Frame` — GIF keeps a persistent composition canvas, APNG keeps
/// `current` plus `previous` — which is what `scratch_per_pixel` models, using
/// the same decoder-specific figure admission already applied.
///
/// Charging only the single-frame peak was a real under-count: a long animation
/// decodes every frame's pixels but would debit just one frame's worth, letting
/// a sequence of accepted animations run past the aggregate envelope while the
/// counter still reported headroom.
fn validate_animation_frames(
    frames: image::Frames<'_>,
    source: &str,
    mime: &str,
    projected_allocation: u64,
    budget_cap: u64,
    scratch: AnimationScratchModel,
) -> Result<u64, ImageValidationFailure> {
    let scratch_per_pixel = scratch.persistent.saturating_add(scratch.per_frame);
    let effective_cap = MAX_DECODED_IMAGE_ALLOC_BYTES.min(budget_cap);
    let aggregate_cap_is_tighter = budget_cap <= MAX_DECODED_IMAGE_ALLOC_BYTES;
    // Cumulative work: every frame's output buffer plus the scratch the decoder
    // re-allocates for that frame. Both recur per frame, so both accumulate.
    let mut cumulative = 0u64;
    // Sum of the returned frame buffers alone, used for the per-image ceiling
    // check that predates the cumulative model.
    let mut total = 0u64;
    // Largest single-frame peak seen: the frame's own buffer plus the
    // full-canvas decoder state live alongside it.
    let mut peak = 0u64;
    // One canvas of the state the decoder keeps for the whole animation,
    // charged once rather than per frame. Sized from the largest frame, since
    // that state is allocated from the canvas dimensions.
    let mut persistent_scratch = 0u64;

    for frame in frames {
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => {
                // Charge what the decoder actually did before failing.
                //
                // `cumulative` already holds every completed frame's output plus
                // its recurring scratch, and `persistent_scratch` the state held
                // across them; using `total` here would drop the recurring term
                // for every valid frame that preceded the corrupt one, so a long
                // valid prefix followed by a bad frame would leave the budget
                // reporting headroom the decoder had already spent.
                //
                // The failed frame itself also allocated before the error
                // surfaced — decoders reserve a canvas or frame buffer before
                // discovering corrupt data — so add one header projection for
                // that attempt on top of the completed work.
                let attempted = cumulative
                    .saturating_add(persistent_scratch)
                    .saturating_add(projected_allocation);
                return Err(image_error_failure(
                    source, mime, error, attempted, budget_cap,
                ));
            }
        };
        let buffer = frame.buffer();

        if buffer.width() > MAX_DECODED_IMAGE_DIMENSION
            || buffer.height() > MAX_DECODED_IMAGE_DIMENSION
        {
            return Err(invalid_image_failure(
                source,
                mime,
                format!(
                    "frame dimensions {}x{} exceed limit of {MAX_DECODED_IMAGE_DIMENSION}",
                    buffer.width(),
                    buffer.height()
                ),
                cumulative
                    .saturating_add(persistent_scratch)
                    .saturating_add(projected_allocation),
            ));
        }

        let frame_allocation = u64::from(buffer.width()) * u64::from(buffer.height()) * 4;
        // What the decoder actually holds while producing this frame: the
        // frame buffer plus its retained full-canvas state.
        let frame_pixels = u64::from(buffer.width()).saturating_mul(u64::from(buffer.height()));
        let frame_scratch = frame_pixels.saturating_mul(scratch_per_pixel);
        let frame_peak = frame_allocation.saturating_add(frame_scratch);
        // The persistent term is charged once, so track the largest frame's
        // share of it; the recurring term is charged for this frame.
        persistent_scratch =
            persistent_scratch.max(frame_pixels.saturating_mul(scratch.persistent));
        cumulative = cumulative
            .saturating_add(frame_allocation)
            .saturating_add(frame_pixels.saturating_mul(scratch.per_frame));
        peak = peak.max(frame_peak);

        let next_total = total.saturating_add(frame_allocation);
        // Enforce every bound as soon as this frame's cost is known, so the
        // *next* frame is never decoded once the animation cannot fit:
        //
        // - `next_total`  — the returned frame buffers alone.
        // - `frame_peak`  — this one frame's simultaneous allocation, so a
        //   single oversized frame is refused even when the run so far is small.
        // - `cumulative + persistent_scratch` — the running modeled charge.
        //   Without this the loop would decode every frame and only report the
        //   over-budget total on return, which is exactly the work the budget
        //   exists to prevent.
        //
        // The iterator has already produced the current frame by the time these
        // run, so the frame that crosses the allowance is decoded before it is
        // rejected. That overshoot is bounded by the per-frame and per-image
        // caps checked above — at most one frame beyond the limit, never the
        // remainder of the animation.
        let running_charge = cumulative.saturating_add(persistent_scratch);
        if next_total > effective_cap
            || frame_peak > effective_cap
            || running_charge > effective_cap
        {
            let observed = next_total.max(frame_peak).max(running_charge);
            if aggregate_cap_is_tighter {
                return Err(aggregate_budget_failure(source, mime, observed));
            }
            return Err(invalid_image_failure(
                source,
                mime,
                format!(
                    "cumulative frame allocation exceeds per-image limit of \
                     {MAX_DECODED_IMAGE_ALLOC_BYTES} bytes"
                ),
                observed,
            ));
        }
        total = next_total;
    }

    if total == 0 {
        return Err(invalid_image_failure(
            source,
            mime,
            "no frames".to_string(),
            projected_allocation,
        ));
    }

    // Charge the **larger** of two quantities:
    //
    // 1. `cumulative + persistent_scratch` — every frame's output buffer plus
    //    its per-frame transient scratch (e.g. the GIF sub-rectangle, the APNG
    //    raw+conversion pair, the WebP frame/alpha/adapter buffers — all
    //    re-allocated and freed on every iteration), with one canvas of state
    //    that stays live for the whole run (GIF's `non_disposed_frame`; APNG's
    //    `current` and `previous`; WebP's composition canvas). The recurring
    //    part scales with frame count; the persistent part is charged once.
    //
    // 2. `peak` — the largest single-frame allocation (frame output + all
    //    scratch). For a single-frame animation these are equal; for a long
    //    animation option 1 is larger and becomes the binding term.
    //
    // Taking the max keeps a lone oversized frame honestly charged.
    Ok(cumulative.saturating_add(persistent_scratch).max(peak))
}

/// Validate `bytes` against the aggregate decode budget, then decode.
///
/// The per-image cap and the aggregate gate are checked in that order before
/// any pixel work begins. An image that exceeds only its own per-image ceiling
/// is refused without touching `remaining_budget` so valid siblings are not
/// affected; an image whose projection fits the per-image cap but not the
/// remaining shared allowance drives `remaining_budget` to zero, because at
/// that point the request has genuinely run out of decode headroom.
///
/// Callers walk candidates newest-first, so exhaustion drops the *oldest*
/// images — matching [`trim_old_images`], which also sheds oldest-first when
/// the per-request image cap is exceeded.
async fn validate_within_budget(
    source: &str,
    mime: &str,
    bytes: &[u8],
    remaining_budget: &mut u64,
) -> anyhow::Result<u64> {
    if *remaining_budget == 0 {
        return Err(aggregate_budget_failure(source, mime, 0).error);
    }

    let projected_allocation = projected_allocation(source, mime, bytes)?;

    // Check the per-image ceiling before the aggregate gate.
    //
    // A projection that exceeds the independent per-image cap (e.g. an animated
    // WebP whose scratch model is 17 B/px, giving ~525 MB for a 5000x5000
    // canvas) must be refused without closing the shared request allowance: the
    // image is too big on its own merits, not because this request ran out of
    // budget. Checking the aggregate gate first would zero `remaining_budget`
    // and skip every later candidate, including unrelated valid siblings that
    // never got to decode.
    //
    // `validate_image_content_with_projection` carries the same guard, but it
    // is unreachable once the projection also exceeds the aggregate allowance.
    // Pulling it forward classifies the refusal by the ceiling that actually
    // caused it, whichever of the two is crossed first.
    if let Some(failure) = per_image_cap_refusal(source, mime, projected_allocation) {
        return Err(failure.error);
    }

    if projected_allocation > *remaining_budget {
        *remaining_budget = 0;
        return Err(aggregate_budget_failure(source, mime, 0).error);
    }

    let budget_before_decode = *remaining_budget;
    match validate_image_content_with_projection(
        source,
        mime,
        bytes,
        budget_before_decode,
        projected_allocation,
    )
    .await
    {
        Ok(allocation) => {
            // Charge the same model admission reserved against. The decode
            // reports the buffer it can see — the decoded output, or the
            // cumulative frame output for an animation — but the projection
            // also covered decoder scratch that is invisible from out here
            // (the WebP RGBA/alpha temporaries, the animation canvas, and the
            // adapter's RGB->RGBA conversion). Debiting only the visible
            // buffer would let this counter drift below real consumption: with
            // up to 16 candidates permitted, a sequence of valid sub-cap WebPs
            // would each reserve their full peak here and refund most of it,
            // so the request could decode far more than the aggregate envelope
            // claims. The real figure still wins whenever it is larger, which
            // is what keeps a high-bit-depth PNG honestly charged.
            let charge = allocation.max(projected_allocation);
            *remaining_budget = budget_before_decode.saturating_sub(charge);
            Ok(charge)
        }
        Err(failure) => {
            match failure.kind {
                ImageValidationFailureKind::AggregateBudgetExhausted => {
                    *remaining_budget = 0;
                }
                ImageValidationFailureKind::RefusedBeforeDecode => {
                    // A header-only refusal: no decoder ran, so there is no
                    // work to charge. The check that produced it is bounded by
                    // the header parse already paid for by `projected_allocation`,
                    // and the per-request image cap bounds how often it can run,
                    // so leaving the allowance intact cannot be used to repeat
                    // real decode work.
                }
                ImageValidationFailureKind::InvalidImage => {
                    // A corrupt payload still consumed bounded decode work.
                    // Charge at least its admitted canvas, plus any
                    // completed/attempted animation frames reported by the
                    // decoder, while preserving the remainder for unrelated
                    // candidates.
                    let charge = projected_allocation.max(failure.consumed_allocation);
                    *remaining_budget = budget_before_decode.saturating_sub(charge);
                }
            }
            Err(failure.error)
        }
    }
}

/// Decode the image far enough to prove the bytes really are a well-formed
/// image of the declared type. Header sniffing alone cannot do this: an
/// 8-byte PNG signature with no IDAT, a truncated JPEG, or arbitrary data
/// renamed to `.png` all pass a magic-byte check and are only rejected by the
/// provider — as a hard 400 that fails the whole request, including the
/// unrelated text and images batched alongside it.
///
/// The decode is bounded by `Limits` so this validation cannot itself become a
/// decompression-bomb sink: a small payload declaring enormous dimensions is
/// rejected here rather than being allocated.
///
/// `budget_cap` is the caller's remaining aggregate decode budget at the time
/// of this call (see [`AGGREGATE_DECODE_BUDGET_BYTES`]). A multi-frame GIF,
/// APNG, or WebP animation can cost more than the header's single-canvas
/// projection, so the per-image cap and caller budget are also enforced live
/// while every frame is decoded.
///
/// Returns the approximate decoded memory allocation (width × height × 4 bytes
/// for RGBA) so callers can track aggregate budget consumption.
#[cfg(test)]
async fn validate_image_content(
    source: &str,
    mime: &str,
    bytes: &[u8],
    budget_cap: u64,
) -> anyhow::Result<u64> {
    let projected_allocation = projected_allocation(source, mime, bytes)?;
    if projected_allocation > budget_cap {
        return Err(aggregate_budget_failure(source, mime, 0).error);
    }

    validate_image_content_with_projection(source, mime, bytes, budget_cap, projected_allocation)
        .await
        .map_err(|failure| failure.error)
}

async fn validate_image_content_with_projection(
    source: &str,
    mime: &str,
    bytes: &[u8],
    budget_cap: u64,
    projected_allocation: u64,
) -> Result<u64, ImageValidationFailure> {
    #[cfg(test)]
    record_decode_call();

    let format = image_format_for_mime(source, mime).map_err(|error| ImageValidationFailure {
        error,
        consumed_allocation: 0,
        kind: ImageValidationFailureKind::InvalidImage,
    })?;

    // Enforce the per-image allocation cap before any decoder can allocate.
    // `projected_allocation` now returns the decoder's worst-case peak — output
    // bytes from `total_bytes` plus any format-specific temporaries (WebP
    // lossless scratch). Refusing here prevents both the equality-boundary case
    // (4096×4096 RGBA = exactly 64 MiB but the decoder also holds temporaries)
    // and sub-threshold payloads whose actual peak exceeds the cap
    // (e.g. 4000×4000 lossless WebP: 60 MiB projected but ~112 MiB at peak).
    //
    // `Limits::max_alloc` alone is not sufficient: WebPDecoder (image 0.25.10)
    // inherits the trait default for `set_limits`, which checks dimensions but
    // does not enforce the allocation limit, so the cap would be silently
    // dropped on that path.
    //
    // Ordinary invalid-image failure: this is the image's own ceiling, not
    // the shared allowance, so it must not close the budget for siblings.
    // Nothing has been decoded yet, hence a zero charge.
    //
    // `validate_within_budget` applies the same guard before its aggregate
    // gate, so this is the effective check only for callers that arrive here
    // directly.
    if let Some(failure) = per_image_cap_refusal(source, mime, projected_allocation) {
        return Err(failure);
    }

    let source_owned = source.to_string();
    let mime_owned = mime.to_string();
    let bytes_owned = bytes.to_vec();

    // Decode in a blocking pool to avoid stalling the async executor.
    tokio::task::spawn_blocking(move || {
        let effective_cap = MAX_DECODED_IMAGE_ALLOC_BYTES.min(budget_cap);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DECODED_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_DECODED_IMAGE_DIMENSION);
        limits.max_alloc = Some(effective_cap);

        match format {
            image::ImageFormat::Gif => {
                let mut decoder =
                    image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&bytes_owned))
                        .map_err(|error| {
                            image_error_failure(
                                &source_owned,
                                &mime_owned,
                                error,
                                projected_allocation,
                                budget_cap,
                            )
                        })?;
                // `GifDecoder` starts with `Limits::no_limits()`. Apply limits
                // before frame iteration so an oversized canvas/frame is
                // refused by the decoder before its output buffer is allocated.
                //
                // The per-frame buffer is sized from the GIF *image descriptor*,
                // not the logical screen: `next_frame` calls
                // `local_limits.reserve_buffer(frame.width, frame.height, ...)`
                // with the descriptor's dimensions (`src/codecs/gif.rs:326-331`).
                // A descriptor may declare a frame larger than the logical
                // screen, and the frame the iterator yields is the composited
                // *screen-sized* canvas, so an oversized descriptor is invisible
                // both to `projected_allocation` (which reads the logical
                // screen) and to the returned-frame accounting.
                //
                // Clamping the dimension limits to the logical screen closes
                // that gap: the decoder refuses a descriptor exceeding the
                // canvas before the buffer for it is allocated. A GIF whose
                // frames stay within the screen is unaffected, which is every
                // ordinary GIF — the format composites frames onto that canvas.
                let (screen_width, screen_height) = image::ImageDecoder::dimensions(&decoder);
                limits.max_image_width = Some(screen_width.min(MAX_DECODED_IMAGE_DIMENSION));
                limits.max_image_height = Some(screen_height.min(MAX_DECODED_IMAGE_DIMENSION));
                image::ImageDecoder::set_limits(&mut decoder, limits).map_err(|error| {
                    image_error_failure(
                        &source_owned,
                        &mime_owned,
                        error,
                        projected_allocation,
                        budget_cap,
                    )
                })?;
                validate_animation_frames(
                    image::AnimationDecoder::into_frames(decoder),
                    &source_owned,
                    &mime_owned,
                    projected_allocation,
                    budget_cap,
                    GIF_ANIMATION_SCRATCH_MODEL,
                )
            }
            image::ImageFormat::Png => {
                // `with_limits` also passes the allocation cap to the lower
                // level PNG decoder; setting limits only after construction
                // would leave its internal buffers unconstrained.
                let decoder = image::codecs::png::PngDecoder::with_limits(
                    std::io::Cursor::new(&bytes_owned),
                    limits,
                )
                .map_err(|error| {
                    image_error_failure(
                        &source_owned,
                        &mime_owned,
                        error,
                        projected_allocation,
                        budget_cap,
                    )
                })?;
                let is_apng = decoder.is_apng().map_err(|error| {
                    image_error_failure(
                        &source_owned,
                        &mime_owned,
                        error,
                        projected_allocation,
                        budget_cap,
                    )
                })?;
                if is_apng {
                    // Refuse background disposal before the decoder runs: that
                    // branch snapshots the whole disposal region into an
                    // unmetered `Vec`, which no projection can bound. See
                    // `apng_uses_background_disposal`.
                    if apng_uses_background_disposal(&bytes_owned) {
                        return Err(ImageValidationFailure {
                            error: MultimodalError::CorruptImage {
                                input: source_owned.clone(),
                                mime: mime_owned.clone(),
                                reason: "APNG background disposal is not supported: the decoder \
                                         snapshots the full disposal region into an unbounded \
                                         buffer"
                                    .to_string(),
                            }
                            .into(),
                            consumed_allocation: 0,
                            kind: ImageValidationFailureKind::RefusedBeforeDecode,
                        });
                    }
                    let decoder = decoder.apng().map_err(|error| {
                        image_error_failure(
                            &source_owned,
                            &mime_owned,
                            error,
                            projected_allocation,
                            budget_cap,
                        )
                    })?;
                    validate_animation_frames(
                        image::AnimationDecoder::into_frames(decoder),
                        &source_owned,
                        &mime_owned,
                        projected_allocation,
                        budget_cap,
                        APNG_SCRATCH_MODEL,
                    )
                } else {
                    let image = image::DynamicImage::from_decoder(decoder).map_err(|error| {
                        image_error_failure(
                            &source_owned,
                            &mime_owned,
                            error,
                            projected_allocation,
                            budget_cap,
                        )
                    })?;
                    // Report the actual byte count rather than width*height*4.
                    // DynamicImage preserves 16-bit output (e.g. ImageRgb16 = 6
                    // bytes per pixel) so the naive ×4 estimate would undercount
                    // the real allocation by up to 2×.
                    Ok(image.as_bytes().len() as u64)
                }
            }
            image::ImageFormat::WebP => {
                let mut decoder =
                    image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&bytes_owned))
                        .map_err(|error| {
                            image_error_failure(
                                &source_owned,
                                &mime_owned,
                                error,
                                projected_allocation,
                                budget_cap,
                            )
                        })?;
                image::ImageDecoder::set_limits(&mut decoder, limits).map_err(|error| {
                    image_error_failure(
                        &source_owned,
                        &mime_owned,
                        error,
                        projected_allocation,
                        budget_cap,
                    )
                })?;
                if decoder.has_animation() {
                    validate_animation_frames(
                        image::AnimationDecoder::into_frames(decoder),
                        &source_owned,
                        &mime_owned,
                        projected_allocation,
                        budget_cap,
                        WEBP_ANIMATED_SCRATCH_MODEL,
                    )
                } else {
                    let image = image::DynamicImage::from_decoder(decoder).map_err(|error| {
                        image_error_failure(
                            &source_owned,
                            &mime_owned,
                            error,
                            projected_allocation,
                            budget_cap,
                        )
                    })?;
                    // Report the actual allocation, not width*height*4. Still
                    // WebP is Rgb8 (3 bytes per pixel), so the ×4 estimate
                    // would overcharge by 33%; any format-specific variation
                    // is covered by the real buffer size.
                    Ok(image.as_bytes().len() as u64)
                }
            }
            image::ImageFormat::Jpeg => {
                let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes_owned));
                reader.set_format(format);
                reader.limits(limits);
                let image = reader.decode().map_err(|error| {
                    image_error_failure(
                        &source_owned,
                        &mime_owned,
                        error,
                        projected_allocation,
                        budget_cap,
                    )
                })?;
                // The real buffer, for the same reason as the branches above:
                // JPEG decodes to `Rgb8` or `Luma8`, so a width*height*4 charge
                // would not match what was actually allocated either.
                Ok(image.as_bytes().len() as u64)
            }
            _ => Err(invalid_image_failure(
                &source_owned,
                &mime_owned,
                format!("unsupported decoder format: {format:?}"),
                0,
            )),
        }
    })
    .await
    .map_err(|error| {
        invalid_image_failure(
            source,
            mime,
            format!("decode task failed: {error}"),
            projected_allocation,
        )
    })?
}

fn detect_mime(
    path: Option<&Path>,
    bytes: &[u8],
    header_content_type: Option<&str>,
) -> Option<String> {
    if let Some(header_mime) = header_content_type.and_then(normalize_content_type) {
        return Some(header_mime);
    }

    if let Some(path) = path
        && let Some(ext) = path.extension().and_then(|value| value.to_str())
        && let Some(mime) = image_mime_from_extension(ext)
    {
        return Some(mime.to_string());
    }

    image_mime_from_magic(bytes).map(ToString::to_string)
}

fn normalize_content_type(content_type: &str) -> Option<String> {
    let mime = content_type.split(';').next()?.trim().to_ascii_lowercase();
    if mime.is_empty() { None } else { Some(mime) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The projection also assumes zune-jpeg's `arith` feature stays off:
    /// `image` does not enable it, so arithmetic-coded frames fail to decode.
    /// Enabling it would need these walks to model those frames too.
    #[test]
    fn jpeg_projection_matches_locked_decoder_version() {
        let lock_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
        let contents = match std::fs::read_to_string(&lock_path) {
            Ok(contents) => contents,
            // The published crate is tested outside the repository's workspace.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("could not read {}: {error}", lock_path.display()),
        };
        let lock: toml::Table = contents.parse().expect("valid workspace Cargo.lock");
        let versions: Vec<_> = lock["package"]
            .as_array()
            .expect("Cargo.lock package array")
            .iter()
            .filter(|package| package["name"].as_str() == Some("zune-jpeg"))
            .map(|package| {
                package["version"]
                    .as_str()
                    .expect("Cargo.lock package version")
            })
            .collect();
        assert_eq!(
            versions,
            ["0.5.17"],
            "Recheck jpeg_frame_header, jpeg_first_scan, jpeg_retained_metadata_allocation, and \
             jpeg_auxiliary_allocation against the locked decoder before updating this test. \
             See https://github.com/zeroclaw-labs/zeroclaw/pull/11637 for the measurement harness \
             and decoder source references."
        );
    }

    /// A real 1x1 PNG. Tests that need a *loadable* image must use this: a
    /// bare 8-byte PNG signature passes header sniffing but is not decodable,
    /// which is exactly what `validate_image_content` now rejects.
    fn valid_png() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 0, 0, 255]),
        ))
        .write_to(&mut buf, image::ImageFormat::Png)
        .expect("test PNG encodes");
        buf.into_inner()
    }

    fn valid_jpeg() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([255, 0, 0])))
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .expect("test JPEG encodes");
        buf.into_inner()
    }

    fn jpeg_with_declared_dimensions(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = valid_jpeg();
        let sof = bytes
            .windows(2)
            .position(|marker| marker[0] == 0xff && is_zune_jpeg_frame_marker(marker[1]))
            .expect("encoded test JPEG has a frame header");
        bytes[sof + 5..sof + 7].copy_from_slice(&height.to_be_bytes());
        bytes[sof + 7..sof + 9].copy_from_slice(&width.to_be_bytes());
        bytes
    }

    fn jpeg_sof_header(width: u16, height: u16, sampling: &[(u8, u8)]) -> Vec<u8> {
        let segment_len = 8usize + sampling.len() * 3;
        let mut bytes = vec![
            0xff,
            0xd8,
            0xff,
            0xc0,
            (segment_len >> 8) as u8,
            segment_len as u8,
            8,
            (height >> 8) as u8,
            height as u8,
            (width >> 8) as u8,
            width as u8,
            sampling.len() as u8,
        ];
        for (index, &(horizontal, vertical)) in sampling.iter().enumerate() {
            bytes.extend_from_slice(&[(index + 1) as u8, (horizontal << 4) | vertical, 0]);
        }
        bytes
    }

    /// A 17x9 frame header of type `sof_marker` followed by a first SOS that
    /// selects `scan_ids`. Component IDs are 1-based, as in [`jpeg_sof_header`].
    fn jpeg_frame_and_first_scan(
        sof_marker: u8,
        sampling: &[(u8, u8)],
        scan_ids: &[u8],
    ) -> Vec<u8> {
        let mut bytes = jpeg_sof_header(17, 9, sampling);
        bytes[3] = sof_marker;
        bytes.extend_from_slice(&[
            0xff,
            0xda,
            0x00,
            (6 + 2 * scan_ids.len()) as u8,
            scan_ids.len() as u8,
        ]);
        for &id in scan_ids {
            bytes.extend_from_slice(&[id, 0x00]);
        }
        bytes.extend_from_slice(&[0x00, 0x3f, 0x00]);
        bytes
    }

    /// An ordinary encoded photo: `image`'s encoder writes a sequential
    /// single-scan JPEG.
    fn encoded_jpeg(width: u32, height: u32) -> Vec<u8> {
        let photo = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
        });
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(photo)
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .expect("test JPEG encodes");
        buf.into_inner()
    }

    /// `bytes` with its sequential frame header relabelled as progressive.
    fn relabelled_progressive(mut bytes: Vec<u8>) -> Vec<u8> {
        let sof = bytes
            .windows(2)
            .position(|marker| marker == [0xff, 0xc0])
            .expect("encoded test JPEG has a baseline frame header");
        bytes[sof + 1] = 0xc2;
        bytes
    }

    /// A tiny PNG whose IHDR declares `width` x `height`. The payload stays a
    /// few dozen bytes, so it sails past `validate_size`; only the decode
    /// limits stop it. Used to prove a decompression bomb is refused before
    /// the declared pixel buffer is ever allocated.
    fn png_bomb(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut table = [0u32; 256];
            for (i, slot) in table.iter_mut().enumerate() {
                let mut c = i as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xEDB8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
                *slot = c;
            }
            let mut crc = 0xFFFF_FFFFu32;
            for b in data {
                crc = table[((crc ^ u32::from(*b)) & 0xFF) as usize] ^ (crc >> 8);
            }
            crc ^ 0xFFFF_FFFF
        }

        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        // bit depth 8, color type 2 (RGB), default compression/filter/interlace.
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);

        let mut out = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&crc32(b"IEND").to_be_bytes());
        out
    }

    // Dispositions and preparation agreement only: this test never calls the
    // token estimator. The estimator is pinned by
    // `message_image_summary_counts_declared_carrier_attachments_not_body_markers`
    // below and by the runtime history tests that charge declared
    // attachments.
    #[tokio::test]
    async fn image_marker_dispositions_match_preparation() {
        let temp = tempfile::tempdir().unwrap();
        let marker = |name: &str| {
            let path = temp.path().join(format!("{name}.png"));
            std::fs::write(&path, valid_png()).unwrap();
            format!("[IMAGE:{}]", path.display())
        };

        // Native shape: the tool carrier before the current user turn is
        // Stripped, both tool rounds inside the current turn stay Normalized,
        // and the assistant's marker is Literal (dispatched verbatim). The
        // first current-turn round declares its image at the fixed position;
        // the second is a legacy carrier whose body marker is text.
        let declared_png = {
            let path = temp.path().join("native-tool-round-one.png");
            std::fs::write(&path, valid_png()).unwrap();
            path.display().to_string()
        };
        let native = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("hi {}", marker("native-user-early"))),
            ChatMessage::assistant(format!("yo {}", marker("native-assistant"))),
            ChatMessage::tool(format!("early result {}", marker("native-tool-early"))),
            ChatMessage::user(format!("turn two {}", marker("native-user-current"))),
            ChatMessage::assistant("calling"),
            ChatMessage::tool(native_carrier("call-1", "round one", &[declared_png])),
            ChatMessage::assistant("calling again"),
            ChatMessage::tool(format!("round two {}", marker("native-tool-round-two"))),
        ];
        assert_eq!(
            image_marker_dispositions(&native),
            vec![
                ImageMarkerDisposition::Literal,    // system
                ImageMarkerDisposition::Normalized, // user message
                ImageMarkerDisposition::Literal,    // assistant: verbatim text
                ImageMarkerDisposition::Stripped,   // tool carrier before the current turn
                ImageMarkerDisposition::Normalized, // user message
                ImageMarkerDisposition::Literal,    // assistant
                ImageMarkerDisposition::Normalized, // current turn, first tool round
                ImageMarkerDisposition::Literal,    // assistant
                ImageMarkerDisposition::Normalized, // current turn, second tool round
            ]
        );

        // Prompt-mode shape: a `[Tool results]` carrier before the current
        // turn is Stripped, and the same carriers inside the current turn are
        // Normalized without opening a new turn.
        let prompt_mode = vec![
            ChatMessage::user(format!(
                "[Tool results]\nearly carrier {}",
                marker("prompt-early")
            )),
            ChatMessage::user(format!("turn {}", marker("prompt-user"))),
            ChatMessage::assistant("called"),
            ChatMessage::user(format!(
                "[Tool results]\ncarrier one {}",
                marker("prompt-carrier-one")
            )),
            ChatMessage::user(format!(
                "[Tool results]\ncarrier two {}",
                marker("prompt-carrier-two")
            )),
        ];
        assert_eq!(
            image_marker_dispositions(&prompt_mode),
            vec![
                ImageMarkerDisposition::Stripped, // carrier before the current turn
                ImageMarkerDisposition::Normalized, // the real user message
                ImageMarkerDisposition::Literal,  // assistant
                ImageMarkerDisposition::Normalized, // carrier inside the current turn
                ImageMarkerDisposition::Normalized, // carrier inside the current turn
            ]
        );

        // Dispositions do not model the config-dependent cap or age trim, so
        // the fixture stays under the cap and the age trim stays off; what
        // preparation does to each message must then match its disposition.
        let config = MultimodalConfig {
            max_images: 8,
            ..Default::default()
        };

        for (name, history) in [("native", &native), ("prompt_mode", &prompt_mode)] {
            let dispositions = image_marker_dispositions(history);
            let prepared = prepare_messages_for_provider(history, &config)
                .await
                .unwrap();
            assert_eq!(prepared.messages.len(), history.len());

            for (index, (original, disposition)) in
                history.iter().zip(dispositions.iter()).enumerate()
            {
                let content = &prepared.messages[index].content;
                let inline_image = content.contains("data:image/png;base64,");
                let had_marker = original.content.contains(".png");
                // Carrier shape through the production predicates: a declared
                // carrier's images are its attachments, and a legacy
                // carrier's body markers are text preparation never promotes.
                let declared_carrier = is_tool_result_carrier(&original.role, &original.content)
                    && classify(&original.role, &original.content)
                        .is_some_and(|parts| parts.declared);
                let legacy_carrier =
                    is_tool_result_carrier(&original.role, &original.content) && !declared_carrier;
                match disposition {
                    ImageMarkerDisposition::Normalized => {
                        if legacy_carrier {
                            // Still Normalized: its turn is live. But nothing
                            // is promoted, so the body markers survive as
                            // verbatim text and no image block appears.
                            assert!(
                                !inline_image,
                                "{name}[{index}] a legacy carrier never dispatches an image block"
                            );
                            assert!(
                                content.contains(".png"),
                                "{name}[{index}] a legacy carrier's body markers stay text"
                            );
                        } else {
                            assert!(
                                inline_image,
                                "{name}[{index}] Normalized must dispatch an image block"
                            );
                            assert!(
                                !content.contains(".png"),
                                "{name}[{index}] Normalized must not replay the raw path"
                            );
                        }
                    }
                    ImageMarkerDisposition::Stripped => {
                        assert!(
                            !inline_image,
                            "{name}[{index}] Stripped must not dispatch an image block"
                        );
                        // Both stale carriers in these fixtures are legacy:
                        // replay delivers the body verbatim, marker and all.
                        assert!(
                            content.contains(".png"),
                            "{name}[{index}] a stale legacy carrier is delivered as its bytes"
                        );
                    }
                    ImageMarkerDisposition::Literal => {
                        assert!(
                            !inline_image,
                            "{name}[{index}] Literal must not dispatch an image block"
                        );
                        if had_marker {
                            assert!(
                                content.contains(".png"),
                                "{name}[{index}] Literal must replay the marker verbatim"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn image_marker_summary_matches_parse_image_markers() {
        let placeholder = "[IMAGE:...]";
        let content = format!(
            "  see [IMAGE:/tmp/a.png] plus {placeholder} and [IMAGE:/tmp/wrapped-\nlong.png] ok  "
        );
        let (cleaned, refs) = parse_image_markers(&content);
        let summary = image_marker_summary(&content);

        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0], "/tmp/a.png");
        assert_eq!(refs[1], "/tmp/wrapped-long.png");
        assert_eq!(summary.image_refs, refs.len());

        // Every byte the scanner keeps as text, placeholder included, without
        // the trim parse applies to its cleaned string.
        let expected_text = format!("  see  plus {placeholder} and  ok  ");
        assert_eq!(summary.text_bytes, expected_text.len());
        assert_eq!(summary.text_bytes, cleaned.len() + 4);
    }

    #[test]
    fn message_image_summary_counts_declared_carrier_attachments_not_body_markers() {
        // The body quotes three marker strings, one a plausible data URI.
        // Under the attachment-identity contract all three are text: a
        // carrier's images are its declared attachments, never its body.
        let body = "quote [IMAGE:/tmp/one.png] and [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUg] and [IMAGE:/tmp/three.png] verbatim";

        // A declared prompt carrier with two image attachments.
        let prompt_declared = ChatMessage::user(prompt_carrier(
            body,
            &[
                "/tmp/declared-a.png".to_string(),
                "/tmp/declared-b.png".to_string(),
            ],
        ));
        let summary = message_image_summary(&prompt_declared);
        assert_eq!(summary.image_refs, 2);
        // The delivered body is the carrier text with its image attachment
        // lines lifted, exactly what the user arm hands the provider.
        let (delivered, lifted) = parse_user_message_image_refs(&prompt_declared.content);
        assert_eq!(lifted.len(), 2);
        assert_eq!(summary.text_bytes, delivered.len());
        assert_eq!(
            summary.text_bytes,
            render_prompt_tool_carrier(body, &[]).len()
        );

        // The same body as a declared native carrier with two attachments:
        // delivery is the envelope's content string, the body itself.
        let native_declared = ChatMessage::tool(native_carrier(
            "tc1",
            body,
            &[
                "/tmp/declared-a.png".to_string(),
                "/tmp/declared-b.png".to_string(),
            ],
        ));
        let summary = message_image_summary(&native_declared);
        assert_eq!(summary.image_refs, 2);
        assert_eq!(summary.text_bytes, body.len());

        // A legacy prompt carrier (results prefix, no count header): its
        // three body markers are text and nothing is promoted.
        let legacy_prompt = ChatMessage::user(format!("[Tool results]\n{body}"));
        assert_eq!(message_image_summary(&legacy_prompt).image_refs, 0);

        // A legacy native carrier (envelope without the attachments key):
        // same rule, zero promoted images.
        let legacy_native = ChatMessage::tool(
            serde_json::json!({"tool_call_id": "tc1", "content": body}).to_string(),
        );
        assert_eq!(message_image_summary(&legacy_native).image_refs, 0);

        // An ordinary user message keeps the text-level scan: one marker,
        // one image.
        let ordinary = ChatMessage::user("look [IMAGE:/tmp/user.png] now");
        assert_eq!(message_image_summary(&ordinary).image_refs, 1);
    }

    fn image_marker(target: impl Into<String>) -> zeroclaw_api::media::AttachmentReference {
        zeroclaw_api::media::AttachmentReference {
            target: target.into(),
            kind: zeroclaw_api::media::AttachmentKind::Image,
        }
    }

    /// A native tool-result carrier in the shape the runtime writes: call id,
    /// verbatim body, and the attachments array (always present).
    fn native_carrier(tool_call_id: &str, body: &str, images: &[String]) -> String {
        let attachments: Vec<_> = images.iter().map(|t| image_marker(t.clone())).collect();
        serde_json::json!({
            "tool_call_id": tool_call_id,
            "content": body,
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string()
    }

    /// A prompt-mode tool-result carrier: results prefix, count header, marker
    /// lines, verbatim body.
    fn prompt_carrier(body: &str, images: &[String]) -> String {
        let attachments: Vec<_> = images.iter().map(|t| image_marker(t.clone())).collect();
        zeroclaw_api::tool_carrier::render_prompt_tool_carrier(body, &attachments)
    }

    /// The image targets a native carrier declares, read at the fixed
    /// position.
    fn carrier_image_targets(content: &str) -> Vec<String> {
        zeroclaw_api::tool_carrier::parse_native_tool_carrier(content)
            .map(|parsed| {
                parsed
                    .attachments
                    .into_iter()
                    .filter(|m| m.kind == zeroclaw_api::media::AttachmentKind::Image)
                    .map(|m| m.target)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn image_failure_reporting_tracks_reference_and_kind_until_success() {
        let mut cache = LocalImageCache::new();
        let reference = "/tmp/missing.png";

        assert!(cache.should_report_failure(reference, "image_source_not_found"));
        assert!(!cache.should_report_failure(reference, "image_source_not_found"));
        assert!(cache.should_report_failure(reference, "local_read_failed"));
        assert!(!cache.should_report_failure(reference, "local_read_failed"));

        cache.clear_reported_failures(reference);

        assert!(cache.should_report_failure(reference, "image_source_not_found"));
        assert!(cache.should_report_failure(reference, "local_read_failed"));
    }

    #[test]
    fn image_failure_reporting_is_bounded() {
        let mut cache = LocalImageCache::new();
        let active_reference = "/tmp/active.png";
        assert!(cache.should_report_failure(active_reference, "image_source_not_found"));

        for index in 0..REPORTED_IMAGE_FAILURE_MAX_ENTRIES {
            assert!(cache.should_report_failure(
                &format!("/tmp/missing-{index}.png"),
                "image_source_not_found"
            ));
            assert!(!cache.should_report_failure(active_reference, "image_source_not_found"));
        }

        assert_eq!(
            cache.reported_failures.len(),
            REPORTED_IMAGE_FAILURE_MAX_ENTRIES
        );
        assert!(!cache.should_report_failure(active_reference, "image_source_not_found"));
        assert!(cache.should_report_failure("/tmp/missing-0.png", "image_source_not_found"));
    }

    #[test]
    fn image_failure_reporting_does_not_retain_large_references() {
        let mut cache = LocalImageCache::new();
        let reference = format!("data:image/png;base64,{}", "x".repeat(1024 * 1024));

        assert!(cache.should_report_failure(&reference, "invalid_marker"));

        let (stored_reference, stored_kind) = cache.reported_failures.front().unwrap();
        assert_eq!(stored_reference, &image_failure_reference_key(&reference));
        assert_eq!(stored_reference.len(), 32);
        assert_eq!(*stored_kind, "invalid_marker");
    }

    #[tokio::test]
    async fn cached_preparation_retries_and_resets_missing_image_failure() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("restored.png");
        let reference = image_path.to_string_lossy().to_string();
        let messages = vec![ChatMessage::user(format!("Look [IMAGE:{reference}]"))];
        let config = MultimodalConfig::default();
        let mut cache = LocalImageCache::new();

        for _ in 0..2 {
            let prepared = prepare_messages_for_provider_cached(&messages, &config, &mut cache)
                .await
                .unwrap();
            assert!(!prepared.contains_images);
            assert!(
                prepared.messages[0]
                    .content
                    .contains("1 attached image(s) could not be loaded")
            );
            assert_eq!(cache.reported_failures.len(), 1);
        }

        // A real decodable PNG, not a bare signature: content validation
        // rejects bytes that only carry the magic number, so the restored
        // file must actually decode for the retry to succeed.
        std::fs::write(&image_path, valid_png()).unwrap();
        let restored = prepare_messages_for_provider_cached(&messages, &config, &mut cache)
            .await
            .unwrap();
        assert!(restored.contains_images);
        assert!(
            restored.messages[0]
                .content
                .contains("data:image/png;base64,")
        );
        assert!(cache.reported_failures.is_empty());

        std::fs::remove_file(&image_path).unwrap();
        let missing_again = prepare_messages_for_provider_cached(&messages, &config, &mut cache)
            .await
            .unwrap();
        assert!(!missing_again.contains_images);
        assert_eq!(cache.reported_failures.len(), 1);
    }

    #[tokio::test]
    async fn cached_local_image_honors_the_current_size_limit() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("cached.png");
        let image = valid_png();
        std::fs::write(&image_path, &image).unwrap();
        let reference = image_path.to_string_lossy().to_string();
        let mut cache = LocalImageCache::new();
        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;

        normalize_local_image_cached(&reference, image.len(), &mut cache, &mut budget)
            .await
            .expect("the initial request should populate the cache");

        let error =
            normalize_local_image_cached(&reference, image.len() - 1, &mut cache, &mut budget)
                .await
                .expect_err("a lowered live limit must still reject the cached image");

        assert!(matches!(
            error.downcast_ref::<MultimodalError>(),
            Some(MultimodalError::ImageTooLarge {
                size_bytes,
                max_bytes,
                ..
            }) if *size_bytes == image.len() && *max_bytes == image.len() - 1
        ));
    }

    /// Canonical 1x1 PNG payload: 68 characters, a multiple of four, standard
    /// alphabet, no padding. Every accept case below uses it.
    const CANONICAL_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGMAAQAABQAB";

    const TEN_MB: usize = 10 * 1024 * 1024;

    // Every test in this block fails to compile before the change: the
    // splitter and its rejection enum did not exist.

    #[test]
    fn split_data_uri_accepts_canonical_payload() {
        let uri = format!("data:image/png;base64,{CANONICAL_PNG_B64}");
        let (media_type, payload) =
            split_base64_image_data_uri(&uri, TEN_MB).expect("canonical PNG data URI accepted");
        assert_eq!(media_type, "image/png");
        assert_eq!(payload, CANONICAL_PNG_B64);
    }

    #[test]
    fn split_data_uri_accepts_uppercase_media_type_and_extra_parameters() {
        // The allowlist comparison is case-insensitive, and the header may
        // carry parameters before `;base64`.
        let uri = format!("data:IMAGE/PNG;charset=binary;base64,{CANONICAL_PNG_B64}");
        let (media_type, payload) =
            split_base64_image_data_uri(&uri, TEN_MB).expect("upper-case media type accepted");
        // Returned verbatim — the caller lowercases it once when it builds a
        // wire block.
        assert_eq!(media_type, "IMAGE/PNG");
        assert_eq!(payload, CANONICAL_PNG_B64);
    }

    #[test]
    fn split_data_uri_accepts_every_allowlisted_media_type() {
        for mime in PROVIDER_IMAGE_MIME_TYPES {
            let uri = format!("data:{mime};base64,{CANONICAL_PNG_B64}");
            let (media_type, _) = split_base64_image_data_uri(&uri, TEN_MB)
                .unwrap_or_else(|reason| panic!("{mime} rejected: {reason}"));
            assert_eq!(media_type, *mime);
        }
    }

    #[test]
    fn split_data_uri_accepts_well_formed_padding() {
        // `AA==` has its final-quartet padding bits clear; so does `AAA=`.
        let two_pad = split_base64_image_data_uri("data:image/png;base64,AA==", TEN_MB);
        assert_eq!(two_pad.map(|(_, payload)| payload), Ok("AA=="));
        let one_pad = split_base64_image_data_uri("data:image/png;base64,AAA=", TEN_MB);
        assert_eq!(one_pad.map(|(_, payload)| payload), Ok("AAA="));
    }

    #[test]
    fn split_data_uri_rejects_non_data_uris() {
        for candidate in [
            "/tmp/screenshot.png",
            r"C:\Users\leo\shot.png",
            "http://example.com/a.png",
            "https://example.com/a.png",
            // A `data:` prefix with no comma has no payload to split.
            "data:image/png;base64",
        ] {
            assert_eq!(
                split_base64_image_data_uri(candidate, TEN_MB),
                Err(ImageDataUriRejection::NotADataUri),
                "expected {candidate} to be rejected as a non-data URI"
            );
        }
    }

    #[test]
    fn split_data_uri_rejects_missing_base64_declaration() {
        // Matched case-sensitively, as `normalize_data_uri` already does.
        assert_eq!(
            split_base64_image_data_uri("data:image/png,AAAA", TEN_MB),
            Err(ImageDataUriRejection::NotBase64Encoded)
        );
        assert_eq!(
            split_base64_image_data_uri("data:image/png;BASE64,AAAA", TEN_MB),
            Err(ImageDataUriRejection::NotBase64Encoded)
        );
    }

    #[test]
    fn split_data_uri_rejects_media_types_outside_the_allowlist() {
        for mime in ["image/svg+xml", "image/bmp", "application/pdf", ""] {
            let uri = format!("data:{mime};base64,{CANONICAL_PNG_B64}");
            assert_eq!(
                split_base64_image_data_uri(&uri, TEN_MB),
                Err(ImageDataUriRejection::UnsupportedMediaType),
                "expected {mime} to be rejected"
            );
        }
    }

    #[test]
    fn split_data_uri_rejects_malformed_base64() {
        for payload in [
            // Empty payload.
            "",
            // Not a multiple of four. Preparation always emits canonical
            // padded base64, so a payload this shape cannot be a real image
            // and Anthropic's decoder would reject it.
            "iVBORw0KGgo",
            "/9j/4AAQSkZJRgABAQEAYABgAAD",
            // Characters outside the standard alphabet.
            "AAA-",
            "AA=A",
            // More than two padding characters.
            "AB==CD==",
            // Final-quartet padding bits set: both fail a strict decoder even
            // though the length and alphabet are fine.
            "AB==",
            "AAB=",
        ] {
            let uri = format!("data:image/png;base64,{payload}");
            assert_eq!(
                split_base64_image_data_uri(&uri, TEN_MB),
                Err(ImageDataUriRejection::MalformedBase64),
                "expected payload {payload:?} to be rejected"
            );
        }
    }

    #[test]
    fn split_data_uri_rejects_payloads_over_the_ceiling() {
        let uri = format!("data:image/png;base64,{CANONICAL_PNG_B64}");
        assert_eq!(
            split_base64_image_data_uri(&uri, CANONICAL_PNG_B64.len() - 1),
            Err(ImageDataUriRejection::TooLarge)
        );
        // Exactly at the ceiling is accepted.
        assert!(split_base64_image_data_uri(&uri, CANONICAL_PNG_B64.len()).is_ok());
    }

    #[test]
    fn split_data_uri_rejections_carry_a_short_reason() {
        assert_eq!(
            ImageDataUriRejection::TooLarge.to_string(),
            "image payload exceeds the per-image ceiling"
        );
        assert_eq!(
            ImageDataUriRejection::MalformedBase64.to_string(),
            "malformed base64 payload"
        );
    }

    #[test]
    fn strip_media_markers_replaces_image_local_path() {
        let input = "Look at [IMAGE:/zeroclaw-data/workspace/telegram_files/photo_1.jpg]";
        assert_eq!(
            strip_media_markers(input),
            format!("Look at {MEDIA_PLACEHOLDER}")
        );
    }

    #[test]
    fn strip_media_markers_replaces_image_data_uri() {
        let input = "Inline [IMAGE:data:image/png;base64,abcd]";
        assert_eq!(
            strip_media_markers(input),
            format!("Inline {MEDIA_PLACEHOLDER}")
        );
    }

    #[test]
    fn strip_media_markers_replaces_all_supported_kinds() {
        // Mirrors `ATTACHMENT_KINDS` in
        // `crates/zeroclaw-channels/src/util.rs`, which is the source of
        // truth for which marker spellings inbound channels can produce.
        let input = "[IMAGE:/a.jpg] [PHOTO:/b.jpg] [DOCUMENT:/c.pdf] [FILE:/d.zip] [VIDEO:/e.mp4] [VOICE:/f.ogg] [AUDIO:/g.wav]";
        let expected = [MEDIA_PLACEHOLDER; 7].join(" ");
        assert_eq!(strip_media_markers(input), expected);
    }

    #[test]
    fn strip_media_markers_is_case_insensitive() {
        // Channel parsers uppercase the kind before comparing, so by the time
        // a marker reaches conversation history it is normally upper-case —
        // but accept lower/mixed case too so we don't depend on that
        // invariant downstream.
        let input = "[image:/a.jpg] [Photo:/b.jpg] [video:/c.mp4]";
        let expected = [MEDIA_PLACEHOLDER; 3].join(" ");
        assert_eq!(strip_media_markers(input), expected);
    }

    #[test]
    fn strip_media_markers_leaves_plain_text_untouched() {
        let input = "No markers here, just text with [brackets] and (parens).";
        assert_eq!(strip_media_markers(input), input);
    }

    #[test]
    fn strip_media_markers_preserves_unrelated_brackets() {
        // Markers that don't match the media kinds are left alone.
        let input = "Use [TODO:foo] and [NOTE:bar] but replace [IMAGE:/x.jpg]";
        assert_eq!(
            strip_media_markers(input),
            format!("Use [TODO:foo] and [NOTE:bar] but replace {MEDIA_PLACEHOLDER}")
        );
    }

    #[test]
    fn media_placeholder_is_prose_not_a_marker() {
        // A model may copy the placeholder from its input into a reply, so it
        // must not be anything the marker grammar recognises: no bracket
        // span, and nothing the strip paths would rewrite again.
        assert!(!MEDIA_PLACEHOLDER.contains('['));
        assert!(!MEDIA_PLACEHOLDER.contains(']'));
        assert!(!MEDIA_PLACEHOLDER.contains(':'));
        assert!(!MEDIA_PLACEHOLDER.contains(['"', '\\']));
        assert_eq!(strip_media_markers(MEDIA_PLACEHOLDER), MEDIA_PLACEHOLDER);
        assert_eq!(
            strip_unplayable_audio_markers(MEDIA_PLACEHOLDER),
            (MEDIA_PLACEHOLDER.to_string(), 0)
        );
        assert!(parse_image_markers(MEDIA_PLACEHOLDER).1.is_empty());
    }

    // ── loadable audio markers degrade; other media kinds keep their paths ──

    #[test]
    fn strip_unplayable_audio_markers_replaces_loadable_audio_path() {
        let (out, n) = strip_unplayable_audio_markers("hear this [AUDIO:/tmp/clip.wav] now");
        assert_eq!(out, format!("hear this {MEDIA_PLACEHOLDER} now"));
        assert_eq!(n, 1);
    }

    #[test]
    fn strip_unplayable_audio_markers_degrades_audio_kinds_only() {
        // The delivery contract: DOCUMENT/FILE/VIDEO/PHOTO paths stay
        // model-visible so the agent can hand them to file tools or copy them
        // into outbound reply markers; only the audio kinds degrade.
        let input = "[PHOTO:/a.jpg] [DOCUMENT:/b.pdf] [FILE:/c.zip] [VIDEO:/d.mp4] [VOICE:/e.ogg] [AUDIO:/f.wav]";
        let (out, n) = strip_unplayable_audio_markers(input);
        assert_eq!(
            out,
            format!(
                "[PHOTO:/a.jpg] [DOCUMENT:/b.pdf] [FILE:/c.zip] [VIDEO:/d.mp4] \
                 {MEDIA_PLACEHOLDER} {MEDIA_PLACEHOLDER}"
            )
        );
        assert_eq!(n, 2);
    }

    #[test]
    fn audio_marker_kinds_is_subset_of_media_marker_kinds() {
        for kind in AUDIO_MARKER_KINDS {
            assert!(
                MEDIA_MARKER_KINDS.contains(kind),
                "audio kind {kind} missing from the full marker vocabulary"
            );
        }
    }

    #[test]
    fn strip_unplayable_audio_markers_leaves_image_marker_untouched() {
        // `[IMAGE:...]` is handled by `parse_image_markers`; the audio
        // stripper must never touch it (that would drop a resolvable image).
        let (out, n) = strip_unplayable_audio_markers("[IMAGE:/a.png] and [AUDIO:/b.wav]");
        assert_eq!(out, format!("[IMAGE:/a.png] and {MEDIA_PLACEHOLDER}"));
        assert_eq!(n, 1);
    }

    #[test]
    fn strip_unplayable_audio_markers_preserves_non_loadable_payloads() {
        // Placeholders, prose, a bare filename, and the no-transcription
        // `[Audio: attached]` note are harmless literal text — keep them.
        for input in [
            "[AUDIO:...]",
            "[VOICE:<clip>]",
            "[Audio: attached]",
            "[AUDIO:example.wav]",
        ] {
            let (out, n) = strip_unplayable_audio_markers(input);
            assert_eq!(out, input, "should preserve non-loadable marker: {input}");
            assert_eq!(
                n, 0,
                "non-loadable marker must not count as stripped: {input}"
            );
        }
    }

    #[test]
    fn strip_unplayable_audio_markers_is_case_insensitive() {
        let (out, n) = strip_unplayable_audio_markers("[Audio:/tmp/clip.wav]");
        assert_eq!(out, MEDIA_PLACEHOLDER);
        assert_eq!(n, 1);
    }

    #[test]
    fn strip_unplayable_audio_markers_handles_data_uri_and_url() {
        let (out, n) = strip_unplayable_audio_markers(
            "[VOICE:data:audio/ogg;base64,AAAA] and [AUDIO:https://x/y.mp3]",
        );
        assert_eq!(out, format!("{MEDIA_PLACEHOLDER} and {MEDIA_PLACEHOLDER}"));
        assert_eq!(n, 2);
    }

    // ── seam-level image sanitize: paths/URLs drop, inline data URIs stay ──

    #[test]
    fn strip_undeliverable_image_markers_replaces_path_and_url() {
        let (out, n) = strip_undeliverable_image_markers(
            "see [IMAGE:/tmp/shot.png] and [IMAGE:https://x/y.png]",
        );
        assert_eq!(
            out,
            format!("see {MEDIA_PLACEHOLDER} and {MEDIA_PLACEHOLDER}")
        );
        assert_eq!(n, 2);
    }

    #[test]
    fn strip_undeliverable_image_markers_keeps_inline_data_uri() {
        let (out, n) =
            strip_undeliverable_image_markers("see [IMAGE:data:image/png;base64,iVBORw0KGgo=]");
        assert_eq!(out, "see [IMAGE:data:image/png;base64,iVBORw0KGgo=]");
        assert_eq!(n, 0);
    }

    #[test]
    fn strip_undeliverable_image_markers_preserves_non_loadable_payloads() {
        // Prose and placeholder markers are harmless literal text and must
        // survive, mirroring `parse_image_markers`.
        for input in ["[IMAGE:...]", "[IMAGE:<screenshot>]", "[IMAGE:shot.png]"] {
            let (out, n) = strip_undeliverable_image_markers(input);
            assert_eq!(out, input, "should preserve non-loadable marker: {input}");
            assert_eq!(
                n, 0,
                "non-loadable marker must not count as stripped: {input}"
            );
        }
    }

    #[test]
    fn strip_undeliverable_image_markers_is_case_sensitive_like_parse() {
        // `parse_image_markers` matches the prefix literally, so a lowercase
        // kind is prose everywhere downstream; the seam helper must agree or
        // it would rewrite text the in-loop path leaves alone.
        let (out, n) = strip_undeliverable_image_markers("[image:/tmp/shot.png]");
        assert_eq!(out, "[image:/tmp/shot.png]");
        assert_eq!(n, 0);
    }

    #[test]
    fn sanitize_image_markers_borrows_clean_input() {
        let messages = [ChatMessage::user("no markers here")];
        assert!(matches!(
            sanitize_image_markers(&messages),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn sanitize_image_markers_borrows_when_only_inline_data_uris_present() {
        let messages = [ChatMessage::user(
            "see [IMAGE:data:image/png;base64,iVBORw0KGgo=]",
        )];
        let sanitized = sanitize_image_markers(&messages);
        // Rebuilt (the regex matched) but byte-identical content.
        assert_eq!(sanitized[0].content, messages[0].content);
    }

    #[test]
    fn sanitize_image_markers_rewrites_path_markers_in_place() {
        // Emits the seam WARN; serialized against the tests that count it.
        // Ordinary user text: the seam replaces a loadable path marker with
        // the placeholder. (A legacy carrier's body is never rewritten here;
        // the legacy-verbatim test pins that.)
        let _seam_warn_guard = SEAM_WARN_WINDOW.lock().unwrap();
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/shot.png");
        let messages = [
            ChatMessage::user("look"),
            ChatMessage::user(format!("saved {marker}")),
        ];
        let sanitized = sanitize_image_markers(&messages);
        assert_eq!(sanitized[0].content, "look");
        assert_eq!(
            sanitized[1].content,
            format!("saved {MEDIA_PLACEHOLDER}"),
            "the marker in ordinary user text must be replaced"
        );
    }

    #[test]
    fn legacy_carriers_cross_every_seam_as_their_bytes() {
        // A legacy carrier (nothing declared at the fixed position) is
        // delivered, replayed, and priced as its bytes: no seam sweeps,
        // strips, or rewrites its body, marker syntax and data URIs
        // included.
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/legacy-shot.png");
        let data_uri = format!("data:image/png;{}iVBORw0KGgo=", "base64,");
        let body = format!("saved {marker} and quoted {data_uri} in prose");

        // Legacy native: a pre-upgrade envelope without the attachments key.
        let legacy_native = ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "tc1",
                "content": body,
            })
            .to_string(),
        );
        // Legacy prompt: the results prefix with no count header.
        let legacy_prompt = ChatMessage::user(format!("[Tool results]\n{body}"));

        for carrier in [&legacy_native, &legacy_prompt] {
            // The one-shot image seam clones a legacy carrier unchanged; its
            // gate never even fires, so the input stays borrowed.
            let messages = [carrier.clone()];
            match sanitize_image_markers(&messages) {
                Cow::Borrowed(borrowed) => {
                    assert_eq!(borrowed[0].content, carrier.content);
                }
                _ => panic!("a legacy carrier must not trigger the image seam"),
            }

            // The stale replay path delivers it verbatim: a history whose
            // latest user turn is past the carrier, so replay, not
            // normalization, is the route it takes.
            let history = vec![
                ChatMessage::system("s"),
                ChatMessage::user("u"),
                ChatMessage::assistant("a"),
                carrier.clone(),
                ChatMessage::user("next"),
            ];
            let current_turn = current_turn_tool_result_indices(&history);
            let replayed = replay_message_without_stale_tool_images(3, carrier, &current_turn);
            assert_eq!(replayed.content, carrier.content);
            assert_eq!(replayed.role, carrier.role);
        }

        // Pricing follows the same rule: a legacy carrier contributes no
        // images, and its summary is its delivered body.
        let native_summary = message_image_summary(&legacy_native);
        assert_eq!(native_summary.image_refs, 0);
        assert_eq!(native_summary.text_bytes, body.len());

        let prompt_summary = message_image_summary(&legacy_prompt);
        assert_eq!(prompt_summary.image_refs, 0);
        assert_eq!(prompt_summary.text_bytes, legacy_prompt.content.len());
    }

    // The assistant history entry for native tool calls is a JSON envelope
    // (`content` / `tool_calls` / `reasoning_content`). `reasoning_content`
    // carries signed thinking blocks and `tool_calls[].extra_content` carries
    // provider signatures; both must replay byte-for-byte, so the seam
    // rewrites only the envelope's `content` field.
    #[test]
    fn sanitize_image_markers_preserves_signed_reasoning_in_assistant_envelope() {
        // The converted declared-carrier fixture drops an attachment, which
        // emits the seam WARN: hold the window so the broadcast warning
        // cannot land in another test's drain window.
        let _seam_warn_guard = SEAM_WARN_WINDOW.lock().unwrap();
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/shot.png");
        let reasoning = format!(r#"{{"thinking":"look at {marker} first","signature":"sig_abc"}}"#);
        let tool_calls = serde_json::json!([{
            "id": "toolu_1",
            "name": "shell",
            "arguments": "{}",
            "extra_content": {"google": {"thought_signature": "sig_gemini"}},
        }]);
        let messages = [
            ChatMessage::assistant(
                serde_json::json!({
                    "content": format!("saved {marker}"),
                    "tool_calls": tool_calls.clone(),
                    "reasoning_content": reasoning.clone(),
                })
                .to_string(),
            ),
            ChatMessage::tool(
                serde_json::json!({
                    "content": "saved",
                    "tool_call_id": "toolu_1",
                    "attachments": [{"kind": "image", "target": "/tmp/shot.png"}],
                })
                .to_string(),
            ),
        ];
        let sanitized = sanitize_image_markers(&messages);
        let parsed: serde_json::Value = serde_json::from_str(&sanitized[0].content)
            .expect("assistant envelope stays valid JSON");
        assert_eq!(
            parsed["content"],
            format!("saved {MEDIA_PLACEHOLDER}"),
            "the marker in the envelope's content field is replaced"
        );
        assert_eq!(
            parsed["reasoning_content"].as_str(),
            Some(reasoning.as_str()),
            "signed thinking must survive the seam byte-for-byte"
        );
        assert_eq!(
            parsed["tool_calls"], tool_calls,
            "tool calls (including extra_content signatures) must round-trip unchanged"
        );
        let tool_parsed: serde_json::Value =
            serde_json::from_str(&sanitized[1].content).expect("tool JSON stays valid");
        assert_eq!(
            tool_parsed["content"], "saved",
            "a declared carrier's body crosses the seam verbatim"
        );
        assert!(
            tool_parsed["attachments"]
                .as_array()
                .is_some_and(|a| a.is_empty()),
            "the undeliverable declared image attachment is dropped from the list"
        );
        assert!(
            !tool_parsed["content"]
                .as_str()
                .is_some_and(|c| c.contains("/tmp/shot.png")),
            "the raw path must not survive as model-visible text"
        );
    }

    // The envelope's only marker lives inside `reasoning_content`, so the
    // `content` rewrite counts zero and the envelope must come back
    // byte-identical. The input is a hand-written non-canonical spelling —
    // `tool_calls` before `content`, a space after a colon, and `\u002f`
    // escapes inside the marker's path — which serde_json would never
    // produce: a re-serialization spells the path with `/` and drops the
    // spaces, so only the zero-rewrite early return can reproduce these
    // exact bytes.
    #[test]
    fn sanitize_image_markers_leaves_assistant_envelope_byte_identical_when_only_reasoning_matches()
    {
        let marker = format!("[{}:{}]", "IMAGE", r"\u002ftmp\u002fshot.png");
        let envelope = format!(
            r#"{{"tool_calls": [{{"id": "toolu_1", "name": "shell", "arguments": "{{}}", "extra_content": {{"google": {{"thought_signature": "sig_gemini"}}}}}}], "content": "running the tool", "reasoning_content": "{{\"thinking\":\"look at {marker} first\",\"signature\":\"sig_abc\"}}"}}"#
        );
        let messages = [ChatMessage::assistant(envelope)];
        let sanitized = sanitize_image_markers(&messages);
        assert_eq!(
            sanitized[0].content, messages[0].content,
            "an envelope whose content is untouched must not be re-serialized"
        );
    }

    // A malformed call list (an element missing `name`/`arguments`) makes
    // every adapter replay the whole blob as plain assistant text, so the
    // seam must sanitize it as plain text too: fail-closed whole-string
    // rewrite, not field-wise protection that would leave a marker inside
    // `reasoning_content` untouched.
    #[test]
    fn sanitize_image_markers_rewrites_whole_string_when_tool_calls_do_not_deserialize() {
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/shot.png");
        let reasoning = format!(r#"{{"thinking":"look at {marker} first","signature":"sig_abc"}}"#);
        let envelope = serde_json::json!({
            "content": "running",
            "tool_calls": [{"id": "x"}],
            "reasoning_content": reasoning,
        })
        .to_string();
        let messages = [ChatMessage::assistant(envelope)];
        let sanitized = sanitize_image_markers(&messages);
        assert!(
            sanitized[0].content.contains(MEDIA_PLACEHOLDER),
            "a malformed call list must fall back to the whole-string rewrite: {}",
            sanitized[0].content
        );
        assert!(
            !sanitized[0].content.contains("/tmp/shot.png"),
            "the marker inside the reasoning field must not survive as a raw path: {}",
            sanitized[0].content
        );
    }

    /// Serializes the seam tests that assert on the seam WARN emission: the
    /// capture subscriber is broadcast, so a warning emitted by one test
    /// would land in the other's drain window.
    static SEAM_WARN_WINDOW: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn sanitize_image_markers_keeps_declared_carrier_bodies_verbatim() {
        let _seam_warn_guard = SEAM_WARN_WINDOW.lock().unwrap();
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // A tool that read a source file quoting a path marker and declared
        // no attachments: the body is text under the attachment-identity
        // contract and must cross the seam byte for byte.
        let marker = zeroclaw_api::tool_carrier::marker_line(&image_marker("/tmp/example.png"));
        let body = format!("source: {marker} end");

        // Native declared-zero envelope (empty attachments array).
        let native = ChatMessage::tool(native_carrier("tc1", &body, &[]));
        let messages = [native.clone()];
        let sanitized = sanitize_image_markers(&messages);
        assert_eq!(
            sanitized[0].content, native.content,
            "a declared native carrier's body must pass the seam byte for byte"
        );

        // Prompt carrier with a real count-zero header.
        let prompt = ChatMessage::user(prompt_carrier(&body, &[]));
        let messages = [prompt.clone()];
        let sanitized = sanitize_image_markers(&messages);
        assert_eq!(
            sanitized[0].content, prompt.content,
            "a declared prompt carrier's body must pass the seam byte for byte"
        );
        let parsed = zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&sanitized[0].content)
            .expect("carrier stays parseable");
        assert!(parsed.declared);
        assert!(parsed.attachments.is_empty(), "no rebuild may add lines");
        assert_eq!(parsed.text, body);

        let mut seam_warnings = 0usize;
        while let Ok(value) = rx.try_recv() {
            if let Some(message) = value.get("message").and_then(|v| v.as_str())
                && message.contains("one-shot dispatch seam")
            {
                seam_warnings += 1;
            }
        }
        assert_eq!(
            seam_warnings, 0,
            "a verbatim declared carrier must not emit the strip warning"
        );

        // Legacy control: a legacy native envelope (no attachments key)
        // with the same quoted marker crosses the seam byte for byte —
        // its bytes are the delivery, and no seam rewrites them.
        let legacy = ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "tc2",
                "content": body.clone(),
            })
            .to_string(),
        );
        let messages = [legacy.clone()];
        let sanitized = sanitize_image_markers(&messages);
        assert_eq!(
            sanitized[0].content, legacy.content,
            "a legacy carrier is cloned unchanged, markers and all"
        );
    }

    // `null` is not an envelope either: without a call list to deserialize,
    // the adapters replay the blob as plain text, and the seam must match.
    #[test]
    fn sanitize_image_markers_rewrites_whole_string_when_tool_calls_is_not_an_array() {
        let marker = format!("[{}:{}]", "IMAGE", "/tmp/shot.png");
        let reasoning = format!(r#"{{"thinking":"look at {marker} first","signature":"sig_abc"}}"#);
        let envelope = serde_json::json!({
            "content": "running",
            "tool_calls": null,
            "reasoning_content": reasoning,
        })
        .to_string();
        let messages = [ChatMessage::assistant(envelope)];
        let sanitized = sanitize_image_markers(&messages);
        assert!(
            sanitized[0].content.contains(MEDIA_PLACEHOLDER),
            "a null call list must fall back to the whole-string rewrite: {}",
            sanitized[0].content
        );
        assert!(
            !sanitized[0].content.contains("/tmp/shot.png"),
            "the marker inside the reasoning field must not survive as a raw path: {}",
            sanitized[0].content
        );
    }

    // Audio twin of the image case: the seam rewrites the envelope's
    // `content` field and leaves the signed reasoning untouched.
    #[test]
    fn sanitize_audio_markers_preserves_signed_reasoning_in_assistant_envelope() {
        // Same as the image twin: the converted fixture drops a declared
        // audio attachment and emits the seam WARN, so hold the window.
        let _seam_warn_guard = SEAM_WARN_WINDOW.lock().unwrap();
        let marker = format!("[{}:{}]", "AUDIO", "/tmp/clip.wav");
        let reasoning = format!(
            r#"{{"thinking":"listen to {marker} before answering","signature":"sig_abc"}}"#
        );
        let tool_calls = serde_json::json!([{
            "id": "toolu_1",
            "name": "shell",
            "arguments": "{}",
            "extra_content": {"google": {"thought_signature": "sig_gemini"}},
        }]);
        let messages = [
            ChatMessage::assistant(
                serde_json::json!({
                    "content": format!("heard {marker}"),
                    "tool_calls": tool_calls.clone(),
                    "reasoning_content": reasoning.clone(),
                })
                .to_string(),
            ),
            ChatMessage::tool(
                serde_json::json!({
                    "content": "heard",
                    "tool_call_id": "toolu_1",
                    "attachments": [{"kind": "audio", "target": "/tmp/clip.wav"}],
                })
                .to_string(),
            ),
        ];
        let sanitized = sanitize_audio_markers(&messages);
        let parsed: serde_json::Value = serde_json::from_str(&sanitized[0].content)
            .expect("assistant envelope stays valid JSON");
        assert_eq!(
            parsed["content"],
            format!("heard {MEDIA_PLACEHOLDER}"),
            "the audio marker in the envelope's content field is replaced"
        );
        assert_eq!(
            parsed["reasoning_content"].as_str(),
            Some(reasoning.as_str()),
            "signed thinking must survive the seam byte-for-byte"
        );
        assert_eq!(
            parsed["tool_calls"], tool_calls,
            "tool calls (including extra_content signatures) must round-trip unchanged"
        );
        let tool_parsed: serde_json::Value =
            serde_json::from_str(&sanitized[1].content).expect("tool JSON stays valid");
        assert_eq!(
            tool_parsed["content"], "heard",
            "a declared carrier's body crosses the seam verbatim"
        );
        assert!(
            tool_parsed["attachments"]
                .as_array()
                .is_some_and(|a| a.is_empty()),
            "the declared audio attachment is dropped from the list"
        );
    }

    // Audio twin of the malformed-call-list case: the envelope's call list
    // does not deserialize, so the adapters replay the blob as plain text
    // and the seam rewrites it as plain text, marker inside
    // `reasoning_content` included.
    #[test]
    fn sanitize_audio_markers_rewrites_whole_string_when_tool_calls_do_not_deserialize() {
        let marker = format!("[{}:{}]", "AUDIO", "/tmp/clip.wav");
        let reasoning = format!(
            r#"{{"thinking":"listen to {marker} before answering","signature":"sig_abc"}}"#
        );
        let envelope = serde_json::json!({
            "content": "running",
            "tool_calls": [{"id": "x"}],
            "reasoning_content": reasoning,
        })
        .to_string();
        let messages = [ChatMessage::assistant(envelope)];
        let sanitized = sanitize_audio_markers(&messages);
        assert!(
            sanitized[0].content.contains(MEDIA_PLACEHOLDER),
            "a malformed call list must fall back to the whole-string rewrite: {}",
            sanitized[0].content
        );
        assert!(
            !sanitized[0].content.contains("/tmp/clip.wav"),
            "the marker inside the reasoning field must not survive as a raw path: {}",
            sanitized[0].content
        );
    }

    #[test]
    fn sanitize_image_markers_drops_undeliverable_declared_attachments() {
        let _seam_warn_guard = SEAM_WARN_WINDOW.lock().unwrap();
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // A declared prompt carrier with one path attachment and one inline
        // data URI: the path reference cannot be validated at this seam, so
        // it drops from the declaration, the inline attachment stays, and
        // the body is byte-identical.
        let path_target = "/tmp/undeclared-shot.png";
        let inline_target = "data:image/png;base64,iVBORw0KGgo=";
        let body = "two shots came back";
        let carrier = ChatMessage::user(prompt_carrier(
            body,
            &[path_target.to_string(), inline_target.to_string()],
        ));

        let messages = [carrier];
        let sanitized = sanitize_image_markers(&messages);
        let parsed = zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&sanitized[0].content)
            .expect("carrier stays parseable");
        assert!(
            parsed.declared,
            "dropping an attachment must not degrade the carrier to legacy"
        );
        assert_eq!(
            parsed.attachments.len(),
            1,
            "only the undeliverable path attachment drops"
        );
        assert_eq!(parsed.attachments[0].target, inline_target);
        assert_eq!(
            parsed.attachments[0].kind,
            zeroclaw_api::media::AttachmentKind::Image
        );
        assert_eq!(parsed.text, body, "the body is byte-identical");
        assert!(
            sanitized[0]
                .content
                .contains(&zeroclaw_api::tool_carrier::marker_line(&image_marker(
                    inline_target
                ))),
            "the retained attachment's line re-renders: {}",
            sanitized[0].content
        );
        assert!(
            !sanitized[0].content.contains(path_target),
            "the dropped reference must not survive anywhere: {}",
            sanitized[0].content
        );

        let mut seam_warnings = 0usize;
        while let Ok(value) = rx.try_recv() {
            if let Some(message) = value.get("message").and_then(|v| v.as_str())
                && message.contains("one-shot dispatch seam")
            {
                seam_warnings += 1;
            }
        }
        assert_eq!(
            seam_warnings, 1,
            "dropping a declared path attachment must emit the fail-closed warning"
        );
    }

    #[tokio::test]
    async fn prepare_messages_preserves_document_marker_for_delivery() {
        // A tool result that declares a document and an audio attachment:
        // the document rides the declared list to the provider — the agent
        // copies that path into an outbound reply marker to deliver the
        // file, and file tools read it on request — while the audio
        // attachment drops, because no provider resolves audio into parts
        // and a bare audio path is not actionable. (A legacy carrier's
        // body keeps its bytes verbatim, audio markers included.)
        let attachments = vec![
            zeroclaw_api::media::AttachmentReference {
                target: "/tmp/report.pdf".to_string(),
                kind: zeroclaw_api::media::AttachmentKind::Document,
            },
            zeroclaw_api::media::AttachmentReference {
                target: "/tmp/note.wav".to_string(),
                kind: zeroclaw_api::media::AttachmentKind::Audio,
            },
        ];
        let envelope = serde_json::json!({
            "tool_call_id": "tc1",
            "content": "generated",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string();
        let history = vec![
            ChatMessage::user("send me the report"),
            ChatMessage::tool(envelope),
        ];
        let cfg = MultimodalConfig::default();
        let prepared = prepare_messages_for_provider(&history, &cfg).await.unwrap();
        let tool_msg = prepared
            .messages
            .iter()
            .find(|m| m.role == "tool")
            .expect("tool message survives prep");
        let parsed = zeroclaw_api::tool_carrier::parse_native_tool_carrier(&tool_msg.content)
            .expect("carrier stays parseable");
        assert!(parsed.declared);
        assert_eq!(
            parsed.attachments.len(),
            1,
            "only the audio attachment drops: {:?}",
            parsed.attachments
        );
        assert_eq!(
            parsed.attachments[0].kind,
            zeroclaw_api::media::AttachmentKind::Document
        );
        assert_eq!(parsed.text, "generated", "the body is verbatim");
        assert!(
            !tool_msg.content.contains("/tmp/note.wav"),
            "the audio path must not reach the provider: {}",
            tool_msg.content
        );
        assert!(
            tool_msg.content.contains("/tmp/report.pdf"),
            "the document path stays declared and model-visible: {}",
            tool_msg.content
        );
    }
    #[tokio::test]
    async fn prepare_messages_strips_audio_but_keeps_image_marker() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("shot.png");
        std::fs::write(&path, valid_png()).unwrap();
        let history = vec![ChatMessage::user(format!(
            "look [IMAGE:{}] and hear [AUDIO:/tmp/clip.wav]",
            path.display()
        ))];
        let cfg = MultimodalConfig::default();
        let prepared = prepare_messages_for_provider(&history, &cfg).await.unwrap();
        let content = &prepared.messages[0].content;
        assert!(
            !content.contains("/tmp/clip.wav"),
            "audio path must be stripped: {content}"
        );
        assert!(content.contains(MEDIA_PLACEHOLDER));
        // The image marker is still normalized to a data URI alongside it.
        assert!(prepared.contains_images, "image still inlined: {content}");
    }

    #[test]
    fn parse_image_markers_extracts_multiple_markers() {
        let input = "Check this [IMAGE:/tmp/a.png] and this [IMAGE:https://example.com/b.jpg]";
        let (cleaned, refs) = parse_image_markers(input);

        assert_eq!(cleaned, "Check this  and this");
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0], "/tmp/a.png");
        assert_eq!(refs[1], "https://example.com/b.jpg");
    }

    #[test]
    fn is_windows_unc_path_accepts_shares_and_rejects_others() {
        assert!(is_windows_unc_path(r"\\server\share\pic.png"));
        assert!(is_windows_unc_path(r"\\server\share\sub\pic.png"));
        // Verbatim / device prefixes are not plain shares.
        assert!(!is_windows_unc_path(r"\\?\C:\Users\me\a.png"));
        assert!(!is_windows_unc_path(r"\\?\UNC\server\share\a.png"));
        assert!(!is_windows_unc_path(r"\\.\PhysicalDrive0"));
        // Needs both a server and a further segment.
        assert!(!is_windows_unc_path(r"\\server"));
        assert!(!is_windows_unc_path(r"\\"));
        // Non-UNC inputs.
        assert!(!is_windows_unc_path("/home/me/a.png"));
        assert!(!is_windows_unc_path(r"C:\Users\me\a.png"));
    }

    #[test]
    fn parse_image_markers_extracts_unc_path() {
        // Regression for theWindows follow-up: `image_info` unwraps the
        // verbatim-UNC prefix (`\\?\UNC\…`) to a plain `\\server\share\…`
        // path, which must be treated as a loadable image reference (not left
        // as literal text) so the image reaches vision models.
        let input = r"File: [IMAGE:\\server\share\pic.png]";
        let (_, refs) = parse_image_markers(input);
        assert_eq!(refs.len(), 1, "UNC marker should be extracted as a ref");
        assert_eq!(refs[0], r"\\server\share\pic.png");
    }

    #[test]
    fn validate_mime_rejects_bmp_but_accepts_provider_supported_types() {
        for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            assert!(
                validate_mime("src", mime).is_ok(),
                "{mime} should be allowed"
            );
        }
        // BMP is detectable but unsupported by vision providers; it must be
        // rejected here so it never breaks the whole provider request.
        let err = validate_mime("src", "image/bmp").unwrap_err();
        assert_eq!(multimodal_error_kind(&err), "unsupported_mime");
    }

    #[tokio::test]
    async fn validate_image_content_accepts_a_real_image() {
        assert!(
            validate_image_content(
                "src",
                "image/png",
                &valid_png(),
                MAX_DECODED_IMAGE_ALLOC_BYTES
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn validate_image_content_rejects_header_only_png() {
        // The exact shape header sniffing cannot catch: a valid PNG signature
        // with no IDAT chunk. Produced by truncated downloads and interrupted
        // writes.
        let header_only = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        let err = validate_image_content(
            "src",
            "image/png",
            &header_only,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .unwrap_err();
        assert_eq!(multimodal_error_kind(&err), "corrupt_image");
    }

    #[tokio::test]
    async fn validate_image_content_rejects_truncated_image() {
        let full = valid_png();
        let truncated = &full[..full.len() / 2];
        let err =
            validate_image_content("src", "image/png", truncated, MAX_DECODED_IMAGE_ALLOC_BYTES)
                .await
                .unwrap_err();
        assert_eq!(multimodal_error_kind(&err), "corrupt_image");
    }

    #[test]
    fn jpeg_projection_accounts_for_padded_sampling_coefficients_and_scratch() {
        // 17x9 pixels with 4:2:0 sampling: two padded MCU columns make the Y
        // plane use 4x2 blocks and
        // each chroma plane uses 2x1. Every coefficient of a sequential
        // frame's full-image planes is an i32 in zune-jpeg 0.5.17.
        let bytes = jpeg_sof_header(17, 9, &[(2, 2), (1, 1), (1, 1)]);
        let auxiliary = jpeg_auxiliary_allocation(&bytes, 17, 9)
            .expect("synthetic SOF should yield a conservative projection");
        let coefficient_bytes = (8 + 2 + 2) * 64 * JPEG_SEQUENTIAL_COEFFICIENT_BYTES;
        let row_scratch =
            (4 + 2 + 2) * 64 * JPEG_ROW_BYTES_PER_SAMPLE * JPEG_SCRATCH_ROWS_MULTIPLIER;
        assert_eq!(auxiliary, coefficient_bytes + row_scratch);
    }

    #[test]
    fn oversized_jpeg_coefficients_are_refused_before_decode() {
        // A 6000x6000 1x1 grayscale JPEG without a first scan needs 144 MB of
        // i32 coefficients before its 36 MB output buffer, so it must fail the
        // 64 MiB per-image admission check without entering the decoder.
        let bytes = jpeg_sof_header(6000, 6000, &[(1, 1)]);
        let auxiliary = jpeg_auxiliary_allocation(&bytes, 6000, 6000).unwrap();
        let projected = 6000u64 * 6000 + auxiliary;
        assert!(projected > MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(per_image_cap_refusal("large.jpg", "image/jpeg", projected).is_some());
    }

    // Same 17x9 4:2:0 shape as the padded-sampling test above.
    const SMALL_420_SEQUENTIAL_COEFFICIENTS: u64 =
        (8 + 2 + 2) * 64 * JPEG_SEQUENTIAL_COEFFICIENT_BYTES;
    const SMALL_420_PROGRESSIVE_COEFFICIENTS: u64 =
        (8 + 2 + 2) * 64 * JPEG_PROGRESSIVE_COEFFICIENT_BYTES;
    const SMALL_420_ROW_SCRATCH: u64 =
        (4 + 2 + 2) * 64 * JPEG_ROW_BYTES_PER_SAMPLE * JPEG_SCRATCH_ROWS_MULTIPLIER;
    const SAMPLING_420: [(u8, u8); 3] = [(2, 2), (1, 1), (1, 1)];
    /// Markers zune-jpeg 0.5.17 maps to frame headers that are not projected,
    /// written out independently of `is_zune_jpeg_frame_marker`.
    const UNPROJECTED_FRAME_MARKERS: [u8; 10] =
        [0xc3, 0xc5, 0xc6, 0xc7, 0xc9, 0xca, 0xcb, 0xcd, 0xce, 0xcf];

    #[test]
    fn sequential_first_scan_with_every_component_charges_row_scratch_only() {
        for sof in [0xc0, 0xc1] {
            let bytes = jpeg_frame_and_first_scan(sof, &SAMPLING_420, &[1, 2, 3]);
            assert_eq!(
                jpeg_auxiliary_allocation(&bytes, 17, 9),
                Some(SMALL_420_ROW_SCRATCH),
                "SOF{:x} decodes rows directly, without coefficient planes",
                sof - 0xc0
            );
        }
        // Scan order does not matter, only coverage.
        let bytes = jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[3, 1, 2]);
        assert_eq!(
            jpeg_auxiliary_allocation(&bytes, 17, 9),
            Some(SMALL_420_ROW_SCRATCH)
        );
    }

    #[test]
    fn progressive_or_split_first_scan_keeps_coefficient_planes() {
        // Progressive planes are i16, sequential ones i32.
        for (sof, scan, coefficients) in [
            (0xc2, &[1, 2, 3][..], SMALL_420_PROGRESSIVE_COEFFICIENTS),
            (0xc2, &[1][..], SMALL_420_PROGRESSIVE_COEFFICIENTS),
            (0xc0, &[1][..], SMALL_420_SEQUENTIAL_COEFFICIENTS),
            (0xc0, &[1, 2][..], SMALL_420_SEQUENTIAL_COEFFICIENTS),
            (0xc1, &[2, 3][..], SMALL_420_SEQUENTIAL_COEFFICIENTS),
        ] {
            let bytes = jpeg_frame_and_first_scan(sof, &SAMPLING_420, scan);
            assert_eq!(
                jpeg_auxiliary_allocation(&bytes, 17, 9),
                Some(coefficients + SMALL_420_ROW_SCRATCH),
                "SOF{:x} with first scan {scan:?} must keep the coefficient charge",
                sof - 0xc0
            );
        }
    }

    #[test]
    fn unclassifiable_first_scan_keeps_coefficient_planes() {
        let full = Some(SMALL_420_SEQUENTIAL_COEFFICIENTS + SMALL_420_ROW_SCRATCH);
        let cases: [(&str, Vec<u8>); 6] = [
            ("no scan header", jpeg_sof_header(17, 9, &SAMPLING_420)),
            (
                "unknown component ID",
                jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[1, 2, 9]),
            ),
            (
                "duplicate component ID",
                jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[1, 1, 2]),
            ),
            ("wrong SOS length", {
                let mut bytes = jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[1, 2, 3]);
                // Low byte of the SOS length, right after the 21-byte SOI + SOF.
                bytes[24] -= 2;
                bytes
            }),
            ("truncated SOS", {
                let mut bytes = jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[1, 2, 3]);
                bytes.truncate(bytes.len() - 4);
                bytes
            }),
            ("standalone marker before the scan", {
                let mut bytes = jpeg_sof_header(17, 9, &SAMPLING_420);
                bytes.extend_from_slice(&[0xff, 0x01]);
                bytes.extend_from_slice(
                    &jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[1, 2, 3])[21..],
                );
                bytes
            }),
        ];
        for (case, bytes) in cases {
            assert_eq!(
                jpeg_auxiliary_allocation(&bytes, 17, 9),
                full,
                "{case} must keep the coefficient charge"
            );
        }
    }

    #[test]
    fn jpeg_projection_charges_both_input_copies() {
        // The validator's owned buffer and `image`'s adapter copy of it are
        // both live for the whole decode.
        let bytes = valid_jpeg();
        let auxiliary = jpeg_auxiliary_allocation(&bytes, 1, 1).unwrap();
        assert_eq!(
            projected_allocation("pixel.jpg", "image/jpeg", &bytes).unwrap(),
            3 + auxiliary
                + 2 * bytes.len() as u64
                + jpeg_retained_metadata_allocation(&bytes)
                + JPEG_MARKER_BODY_SCRATCH_BYTES
        );
    }

    #[tokio::test]
    async fn near_limit_baseline_jpeg_is_refused_once_both_input_copies_count() {
        // A 4000x4000 single-scan baseline frame with 10 MiB of encoded input:
        // output, row scratch, and one input copy fit under the cap, but the
        // second live copy does not.
        let mut bytes = jpeg_with_declared_dimensions(4000, 4000);
        bytes.resize(10 * 1024 * 1024, 0);
        let header = jpeg_frame_header(&bytes).expect("encoded JPEG has a frame header");
        assert!(header.first_scan_decodes_rows);

        let row_scratch = jpeg_auxiliary_allocation(&bytes, 4000, 4000).unwrap();
        let input = bytes.len() as u64;
        let with_one_copy = 4000u64 * 4000 * 3
            + row_scratch
            + input
            + jpeg_retained_metadata_allocation(&bytes)
            + JPEG_MARKER_BODY_SCRATCH_BYTES;
        assert!(with_one_copy <= MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert_eq!(
            projected_allocation("near-limit.jpg", "image/jpeg", &bytes).unwrap(),
            with_one_copy + input
        );

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("near-limit.jpg", "image/jpeg", &bytes, &mut budget)
                .await
                .expect_err("both input copies push the frame over the per-image cap")
        })
        .await;
        assert!(matches!(
            multimodal_error_kind(&error),
            "image_too_large" | "corrupt_image"
        ));
        assert_eq!(decodes, 0);
    }

    /// Largest ICC payload one APP2 chunk carries.
    const ICC_CHUNK_BYTES: usize = 65_535 - 2 - 14;

    /// `bytes` with `total` bytes of ICC profile inserted after SOI as APP2
    /// chunks of at most [`ICC_CHUNK_BYTES`] each.
    fn with_icc_profile(bytes: &[u8], total: usize) -> Vec<u8> {
        const CHUNK: usize = ICC_CHUNK_BYTES;
        let chunks = total.div_ceil(CHUNK);
        assert!(chunks <= 255, "an ICC profile has at most 255 chunks");
        let mut out = bytes[..2].to_vec();
        for index in 0..chunks {
            let len = CHUNK.min(total - index * CHUNK);
            out.extend_from_slice(&icc_chunk((index + 1) as u8, chunks as u8, len));
        }
        out.extend_from_slice(&bytes[2..]);
        out
    }

    /// One APP2 ICC chunk, `seq` of `count`, carrying `len` bytes of profile.
    fn icc_chunk(seq: u8, count: u8, len: usize) -> Vec<u8> {
        let mut chunk = vec![0xff, 0xe2];
        chunk.extend_from_slice(&((2 + 14 + len) as u16).to_be_bytes());
        chunk.extend_from_slice(b"ICC_PROFILE\0");
        chunk.extend_from_slice(&[seq, count]);
        chunk.resize(chunk.len() + len, 0x5a);
        chunk
    }

    #[test]
    fn jpeg_metadata_charge_follows_zune_jpegs_marker_contexts() {
        let per_segment = JPEG_METADATA_SEGMENT_OVERHEAD_BYTES;
        let mut bytes = vec![0xff, 0xd8];
        // APP1 before the frame: 100-byte payload whose own bytes look like an
        // APP2 marker. The payload is skipped, so that pattern is not counted.
        bytes.extend_from_slice(&[0xff, 0xe1, 0x00, 102, 0xff, 0xe2, 0x00, 0x40]);
        bytes.resize(bytes.len() + 96, 0);
        // A DQT segment is skipped by its declared length too (14-byte payload).
        bytes.extend_from_slice(&[0xff, 0xdb, 0x00, 16, 0xff, 0xef, 0x00, 10]);
        bytes.resize(bytes.len() + 10, 0);
        // A one-component sequential frame, so its first scan covers it and
        // segment lengths after the scan are followed.
        bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
        // A one-component SOS header, then entropy-coded bytes: a stuffed
        // zero, a restart marker, and fill bytes are not metadata.
        bytes.extend_from_slice(&[0xff, 0xda, 0x00, 8, 1, 1, 0, 0, 0x3f, 0]);
        bytes.extend_from_slice(&[0x12, 0xff, 0x00, 0x34, 0xff, 0xd0, 0x56, 0xff, 0xff]);
        // APP2 after the scan: 50-byte payload.
        bytes.extend_from_slice(&[0xff, 0xe2, 0x00, 52]);
        bytes.resize(bytes.len() + 50, 0);
        // A restart marker read with a length, as between the scans of a
        // sequential frame. (After this frame's only scan zune-jpeg stops at
        // it instead, so the charge below over-counts.)
        bytes.extend_from_slice(&[0xff, 0xd0, 0x00, 4, 0xaa, 0xbb]);
        // COM: 10-byte payload.
        bytes.extend_from_slice(&[0xff, 0xfe, 0x00, 12]);
        bytes.resize(bytes.len() + 10, 0);
        bytes.extend_from_slice(&[0xff, 0xd9]);
        // Nothing after EOI is parsed.
        bytes.extend_from_slice(&[0xff, 0xe1, 0x00, 102]);
        bytes.resize(bytes.len() + 100, 0);
        assert_eq!(
            jpeg_retained_metadata_allocation(&bytes),
            2 * (100 + 50 + 10) + 3 * per_segment
        );

        // A declared length past the end of the input is charged only for the
        // bytes that are actually there.
        let truncated = [0xff, 0xd8, 0xff, 0xe2, 0x10, 0x00, 1, 2, 3, 4, 5];
        assert_eq!(
            jpeg_retained_metadata_allocation(&truncated),
            2 * 5 + per_segment
        );
    }

    #[test]
    fn header_markers_zune_jpeg_reads_with_a_length_cannot_hide_metadata() {
        // zune-jpeg reads RST, SOI, and TEM before the first scan with a length
        // and skips it, so an EOI or APP pattern inside one must neither end
        // the walk nor make it jump over the profile that follows.
        let mut icc = vec![0xff, 0xe2, 0x03, 0xea];
        icc.resize(icc.len() + 1000, 0x5a);
        for prefix in [
            &[0xff, 0xd8, 0x00, 0x04, 0xff, 0xd9][..],
            &[0xff, 0xd0, 0x00, 0x04, 0xff, 0xd9][..],
            &[0xff, 0x01, 0x00, 0x04, 0xff, 0xd9][..],
            &[0xff, 0xd0, 0x00, 0x06, 0xff, 0xe1, 0xff, 0xff][..],
        ] {
            let mut bytes = vec![0xff, 0xd8];
            bytes.extend_from_slice(prefix);
            bytes.extend_from_slice(&icc);
            assert_eq!(
                jpeg_retained_metadata_allocation(&bytes),
                2 * 1000 + JPEG_METADATA_SEGMENT_OVERHEAD_BYTES,
                "prefix {prefix:02x?}"
            );
        }
    }

    /// A length-6 APP0 (`FF E0 00 06 'ABCD'`) followed directly by one full
    /// ICC chunk, which zune-jpeg parses.
    fn app0_then_icc_block(seq: u8, count: u8) -> Vec<u8> {
        let mut block = vec![0xff, 0xe0, 0x00, 0x06, b'A', b'B', b'C', b'D'];
        block.extend_from_slice(&icc_chunk(seq, count, ICC_CHUNK_BYTES));
        block
    }

    /// Payload of one full ICC chunk: its 14-byte header plus the profile.
    const ICC_CHUNK_PAYLOAD: u64 = 14 + ICC_CHUNK_BYTES as u64;

    #[test]
    fn app0_with_length_six_is_read_to_its_declared_end() {
        let per_segment = JPEG_METADATA_SEGMENT_OVERHEAD_BYTES;
        // zune-jpeg 0.5.17 consumes exactly the declared length, so the EOI
        // right after the APP0 is a marker and nothing after it is parsed.
        let mut bytes = vec![
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x06, b'A', b'B', b'C', b'D', 0xff, 0xd9,
        ];
        bytes.extend_from_slice(&[0xff, 0xe2, 0x03, 0xea]);
        bytes.resize(bytes.len() + 1000, 0x5a);
        assert_eq!(
            jpeg_retained_metadata_allocation(&bytes),
            2 * 4 + per_segment
        );

        // A frame header right after such an APP0 is the one zune-jpeg uses.
        let mut frame = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x06, b'A', b'B', b'C', b'D'];
        frame.extend_from_slice(&jpeg_frame_and_first_scan(0xc0, &[(1, 1)], &[1])[2..]);
        assert!(jpeg_frame_header(&frame).is_some());

        // And the ICC chunk right after one is charged.
        let block = app0_then_icc_block(1, 1);
        assert_eq!(
            jpeg_retained_metadata_allocation(&[&[0xff, 0xd8][..], &block].concat()),
            2 * 4 + per_segment + 2 * ICC_CHUNK_PAYLOAD + per_segment
        );
    }

    #[tokio::test]
    async fn profile_after_a_short_app0_is_charged_at_admission() {
        // An ordinary 3840x2160 photo behind 255 such blocks: ~15.9 MiB of
        // profile that zune-jpeg keeps for the whole decode.
        let photo = encoded_jpeg(3840, 2160);
        let mut bytes = photo[..2].to_vec();
        for seq in 1..=255u8 {
            bytes.extend_from_slice(&app0_then_icc_block(seq, 255));
        }
        bytes.extend_from_slice(&photo[2..]);

        assert!(jpeg_retained_metadata_allocation(&bytes) >= 2 * 255 * ICC_CHUNK_PAYLOAD);
        let projected = projected_allocation("app0.jpg", "image/jpeg", &bytes).unwrap();
        assert!(projected > MAX_DECODED_IMAGE_ALLOC_BYTES);

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("app0.jpg", "image/jpeg", &bytes, &mut budget)
                .await
                .expect_err("the profile takes the frame over the per-image cap")
        })
        .await;
        assert!(matches!(
            multimodal_error_kind(&error),
            "image_too_large" | "corrupt_image"
        ));
        assert_eq!(decodes, 0);
    }

    /// A sequential three-component frame whose first scan names only
    /// component 1, a restart marker in that scan, and `chunks` full ICC
    /// chunks after it. zune-jpeg 0.5.17 reads the restart marker after the
    /// scan with a length, skipping `FF DB FF F0`, then keeps every chunk; a
    /// walk reading the restart marker without one sees a 65,520-byte DQT
    /// instead, and the same fake DQT planted where it lands keeps it out of
    /// step for every chunk.
    fn split_scan_restart_hiding_icc(chunks: u8) -> Vec<u8> {
        let mut bytes = jpeg_sof_header(8, 8, &[(1, 1), (1, 1), (1, 1)]);
        bytes.extend_from_slice(&[
            0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00, 0x2b,
        ]);
        bytes.extend_from_slice(&[0xff, 0xd0, 0x00, 0x06]);
        let fake = [0xff, 0xdb, 0xff, 0xf0];
        let mut lands = bytes.len() + 4 + 0xfff0 - 2;
        bytes.extend_from_slice(&fake);
        for seq in 1..=chunks {
            let start = bytes.len();
            bytes.extend_from_slice(&icc_chunk(seq, chunks, ICC_CHUNK_BYTES));
            if lands >= start + 20 && lands + 4 <= bytes.len() {
                bytes[lands..lands + 4].copy_from_slice(&fake);
                lands += 4 + 0xfff0 - 2;
            }
        }
        bytes.resize(bytes.len().max(lands), 0);
        for component in [2, 3] {
            bytes.extend_from_slice(&[
                0xff, 0xda, 0x00, 0x08, 0x01, component, 0x00, 0x00, 0x3f, 0x00, 0x2b,
            ]);
        }
        bytes.extend_from_slice(&[0xff, 0xd9]);
        bytes
    }

    #[test]
    fn restart_marker_in_a_split_sequential_scan_cannot_hide_metadata() {
        let bytes = split_scan_restart_hiding_icc(8);
        let header = jpeg_frame_header(&bytes).expect("the frame header is projected");
        assert!(!header.progressive && !header.first_scan_decodes_rows);
        assert!(jpeg_retained_metadata_allocation(&bytes) >= 2 * 8 * ICC_CHUNK_PAYLOAD);
    }

    #[test]
    fn restart_markers_between_scans_follow_the_frame_type() {
        // After a scan, an APP2 (30-byte payload), then a restart marker whose
        // next bytes look like an APP1 header with a 20-byte payload. zune-jpeg's
        // progressive marker loop handles that RST without a length and would
        // parse the APP1. Between sequential scans the RST is read with FF E1
        // as its length; after a sequential frame's final scan zune-jpeg 0.5.17
        // stops at it, so the sequential case over-counts. This checks the
        // walk's model of each loop; the synthetic scan data is not decodable.
        let stream = |sof: u8| {
            let mut bytes = jpeg_sof_header(16, 16, &[(1, 1)]);
            bytes[3] = sof;
            bytes.extend_from_slice(&[0xff, 0xda, 0x00, 8, 1, 1, 0, 0, 0x3f, 0, 0x12, 0x34]);
            bytes.extend_from_slice(&[0xff, 0xe2, 0x00, 32]);
            bytes.resize(bytes.len() + 30, 0);
            bytes.extend_from_slice(&[0xff, 0xd0, 0xff, 0xe1, 0x00, 22]);
            bytes.resize(bytes.len() + 20, 0);
            bytes.extend_from_slice(&[0xff, 0xd9]);
            bytes
        };
        let per_segment = JPEG_METADATA_SEGMENT_OVERHEAD_BYTES;
        assert_eq!(
            jpeg_retained_metadata_allocation(&stream(0xc2)),
            2 * (30 + 20) + 2 * per_segment
        );
        assert_eq!(
            jpeg_retained_metadata_allocation(&stream(0xc0)),
            2 * 30 + per_segment
        );
    }

    #[tokio::test]
    async fn metadata_heavy_baseline_photo_is_refused_before_decode() {
        // The ordinary 3840x2160 photo with the largest ICC profile JPEG can
        // carry (255 full chunks, ~15.9 MiB). Output plus both input copies
        // fit under the cap, but the decoder also keeps the profile for the
        // whole decode, which takes the real peak over it.
        const ICC_BYTES: usize = 255 * ICC_CHUNK_BYTES;
        let photo = encoded_jpeg(3840, 2160);
        let bytes = with_icc_profile(&photo, ICC_BYTES);
        let header = jpeg_frame_header(&bytes).expect("encoded JPEG has a frame header");
        assert!(header.first_scan_decodes_rows);

        let metadata = jpeg_retained_metadata_allocation(&bytes);
        assert!(metadata >= 2 * ICC_BYTES as u64);
        let projected = projected_allocation("icc.jpg", "image/jpeg", &bytes).unwrap();
        assert!(projected - metadata < MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(projected > MAX_DECODED_IMAGE_ALLOC_BYTES);

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("icc.jpg", "image/jpeg", &bytes, &mut budget)
                .await
                .expect_err("retained metadata takes the frame over the per-image cap")
        })
        .await;
        assert!(matches!(
            multimodal_error_kind(&error),
            "image_too_large" | "corrupt_image"
        ));
        assert_eq!(decodes, 0);
    }

    #[test]
    fn second_frame_header_before_first_scan_uses_the_malformed_fallback() {
        // A progressive SOF after a baseline one leaves the frame type
        // ambiguous; zune-jpeg rejects the stream, and the projection does not
        // classify it.
        let mut bytes = jpeg_sof_header(17, 9, &SAMPLING_420);
        bytes.extend_from_slice(&jpeg_frame_and_first_scan(0xc2, &SAMPLING_420, &[1, 2, 3])[2..]);
        assert!(jpeg_frame_header(&bytes).is_none());
        assert!(jpeg_auxiliary_allocation(&bytes, 17, 9).is_none());

        // Every other marker zune-jpeg 0.5.17 maps to a frame header is a
        // second frame header too.
        for marker in UNPROJECTED_FRAME_MARKERS {
            let mut bytes = jpeg_sof_header(17, 9, &SAMPLING_420);
            let header_len = bytes.len();
            bytes.extend_from_slice(&[0xff, marker, 0x00, 0x02]);
            bytes.extend_from_slice(
                &jpeg_frame_and_first_scan(0xc0, &SAMPLING_420, &[1, 2, 3])[header_len..],
            );
            assert!(
                jpeg_frame_header(&bytes).is_none(),
                "marker {marker:02x} before the first scan"
            );
        }
    }

    #[test]
    fn unprojected_frame_types_take_the_malformed_fallback() {
        // Lossless (SOF3) decodes in zune-jpeg 0.5.17 but is not modelled;
        // the arithmetic and hierarchical types do not decode. None of them
        // may be projected as an ordinary frame.
        for marker in UNPROJECTED_FRAME_MARKERS {
            // The unprojected frame header comes first; the ordinary frame and
            // scan after it must not be projected in its place.
            let mut bytes = vec![0xff, 0xd8, 0xff, marker, 0x00, 0x02];
            bytes.extend_from_slice(&jpeg_frame_and_first_scan(0xc0, &[(1, 1)], &[1])[2..]);
            assert!(
                jpeg_auxiliary_allocation(&bytes, 17, 9).is_none(),
                "SOF marker {marker:02x}"
            );
        }
    }

    #[test]
    fn frame_height_defined_later_by_dnl_is_refused() {
        // zune-jpeg 0.5.17 accepts a frame height of 0 and takes the height
        // from a later DNL marker, so no header bounds the decode.
        let bytes = jpeg_with_declared_dimensions(17, 0);
        let projected = projected_allocation("dnl.jpg", "image/jpeg", &bytes)
            .expect("the header reports a height of 0 rather than failing");
        assert!(per_image_cap_refusal("dnl.jpg", "image/jpeg", projected).is_some());
    }

    #[tokio::test]
    async fn ordinary_baseline_photo_passes_the_production_validator() {
        // A 3840x2160 4:4:4 photo projects to ~74 MiB when its coefficient
        // planes are charged, which used to refuse it, but a single-scan
        // baseline decode peaks at ~25 MiB.
        let bytes = encoded_jpeg(3840, 2160);
        let header = jpeg_frame_header(&bytes).expect("encoded JPEG has a frame header");
        assert!(header.first_scan_decodes_rows);

        let projected = projected_allocation("photo.jpg", "image/jpeg", &bytes).unwrap();
        assert!(projected <= MAX_DECODED_IMAGE_ALLOC_BYTES, "{projected}");
        let output = 3840u64 * 2160 * 3;
        let progressive = relabelled_progressive(bytes.clone());
        let with_coefficients =
            output + jpeg_auxiliary_allocation(&progressive, 3840, 2160).unwrap();
        assert!(with_coefficients > MAX_DECODED_IMAGE_ALLOC_BYTES);

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let (result, decodes) = counting_decodes(async {
            validate_within_budget("photo.jpg", "image/jpeg", &bytes, &mut budget).await
        })
        .await;
        result.expect("an ordinary baseline photo must be admitted");
        assert_eq!(decodes, 1);

        // The same frame relabelled progressive keeps the coefficient charge
        // and is refused before any pixel decoding.
        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("photo.jpg", "image/jpeg", &progressive, &mut budget)
                .await
                .expect_err("a progressive frame must keep its coefficient charge")
        })
        .await;
        assert!(matches!(
            multimodal_error_kind(&error),
            "image_too_large" | "corrupt_image"
        ));
        assert_eq!(decodes, 0);
    }

    #[tokio::test]
    async fn unprefixed_jpeg_frame_header_cannot_undercharge_admission() {
        let ordinary = valid_jpeg();
        assert!(
            jpeg_frame_header(&ordinary).is_some(),
            "ordinary marker-framed JPEG must retain its precise projection"
        );

        let mut bytes = jpeg_with_declared_dimensions(3000, 3000);
        // An unprefixed SOF2-shaped header claims one component. zune-jpeg's
        // non-strict parser skips these bytes and uses the later real,
        // three-component frame header, so the projection must not accept the
        // fake component count.
        bytes.splice(
            2..2,
            [
                0xc2, 0x00, 0x0b, 0x08, 0x0b, 0xb8, 0x0b, 0xb8, 0x01, 0x01, 0x11, 0x00,
            ],
        );
        assert!(
            jpeg_frame_header(&bytes).is_none(),
            "every projected JPEG marker must have an 0xff prefix"
        );

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let initial_budget = budget;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("large.jpg", "image/jpeg", &bytes, &mut budget)
                .await
                .expect_err("unframed header must use the conservative refusal path")
        })
        .await;
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
        assert_eq!(decodes, 0, "refusal must happen before pixel decoding");
        assert_eq!(
            budget, initial_budget,
            "a per-image refusal must preserve budget for valid siblings"
        );

        validate_within_budget("sibling.png", "image/png", &valid_png(), &mut budget)
            .await
            .expect("a valid sibling must remain admissible");
    }

    #[tokio::test]
    async fn jpeg_tem_marker_cannot_desynchronize_admission_projection() {
        let ordinary = valid_jpeg();
        assert!(jpeg_frame_header(&ordinary).is_some());

        let mut bytes = jpeg_with_declared_dimensions(3000, 3000);
        // TEM is a standalone marker. zune-jpeg does not treat it like the
        // projection's lengthless-marker path, so a fake one-component SOF
        // after TEM could otherwise undercharge the real frame that follows.
        bytes.splice(
            2..2,
            [
                0xff, 0x01, // TEM
                0xff, 0xc2, 0x00, 0x0b, 0x08, 0x0b, 0xb8, 0x0b, 0xb8, 0x01, 0x01, 0x11, 0x00,
            ],
        );
        assert!(
            jpeg_frame_header(&bytes).is_none(),
            "non-FF00 no-length markers must use the conservative refusal path"
        );

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let initial_budget = budget;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("tem.jpg", "image/jpeg", &bytes, &mut budget)
                .await
                .expect_err("TEM marker framing must be refused before decoding")
        })
        .await;
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
        assert_eq!(decodes, 0, "refusal must happen before pixel decoding");
        assert_eq!(budget, initial_budget, "refusal preserves sibling budget");

        validate_within_budget("sibling.png", "image/png", &valid_png(), &mut budget)
            .await
            .expect("a valid sibling must remain admissible");
    }

    #[tokio::test]
    async fn unsupported_jpeg_sof_marker_cannot_undercharge_admission() {
        // What this pins is that a frame marker the walk does not project
        // cannot hide the real frame behind a smaller fake one.
        let mut bytes = jpeg_with_declared_dimensions(5000, 5000);
        // zune-jpeg 0.5.17 maps C3 to a lossless frame header, so the real
        // three-component frame after it is a second frame header and the
        // decode fails. The projection must not trust either header: it takes
        // the malformed-header fallback rather than projecting the smaller
        // fake frame.
        bytes.splice(
            2..2,
            [
                0xff, 0xc3, 0x00, 0x0b, 0x08, 0x0b, 0xb8, 0x0b, 0xb8, 0x01, 0x01, 0x11, 0x00,
            ],
        );

        assert!(jpeg_frame_header(&bytes).is_none());
        assert!(jpeg_auxiliary_allocation(&bytes, 5000, 5000).is_none());

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let initial_budget = budget;
        let (error, decodes) = counting_decodes(async {
            validate_within_budget("unsupported-sof.jpg", "image/jpeg", &bytes, &mut budget)
                .await
                .expect_err("the real frame allocation must exceed the per-image cap")
        })
        .await;
        assert!(
            matches!(
                multimodal_error_kind(&error),
                "image_too_large" | "corrupt_image"
            ),
            "admission must refuse the unsupported-marker payload"
        );
        assert_eq!(decodes, 0, "refusal must happen before pixel decoding");
        assert_eq!(budget, initial_budget, "refusal preserves sibling budget");

        validate_within_budget("sibling.png", "image/png", &valid_png(), &mut budget)
            .await
            .expect("a valid sibling must remain admissible");
    }

    #[tokio::test]
    async fn oversized_data_uri_is_refused_before_base64_decoding() {
        // `STANDARD.decode` sizes its output buffer from the input length, so
        // decoding first and size-checking afterwards lets an oversized marker
        // allocate before any limit applies — on the async preparation task,
        // outside the `spawn_blocking` boundary that isolates pixel decoding.
        //
        // The assertion here is deliberately on the *base64* seam, not the
        // pixel-decode counter. An oversized data URI never reaches the pixel
        // decoder either way: the old ordering decoded the base64, then failed
        // in `validate_size`, so a `DECODE_CALLS == 0` assertion holds both
        // before and after this fix and proves nothing. `BASE64_DECODE_CALLS`
        // is incremented immediately before `STANDARD.decode`, so it is zero
        // only if the encoded-length ceiling refused the payload first.
        // `effective_limits()` returns `(max_images, max_image_size_mb)` — the
        // second value is MEGABYTES, not bytes.
        let cfg = MultimodalConfig::default();
        let (_, max_mb) = cfg.effective_limits();
        let max_bytes = max_mb * 1024 * 1024;

        // Comfortably above `ceil(max_bytes / 3) * 4 + slack`. All-`A` is valid
        // base64, so the old path would have decoded it successfully and only
        // then failed the size check — exactly the allocation being prevented.
        let oversized = "A".repeat(max_bytes / 3 * 4 + 4096);
        let uri = format!("[IMAGE:data:image/png;base64,{oversized}]");

        let (result, base64_decodes) = counting_base64_decodes(async {
            prepare_messages_for_provider(&[ChatMessage::user(uri)], &cfg)
                .await
                .expect("provider preparation does not hard-fail on a refused image")
        })
        .await;

        assert!(
            !result.contains_images,
            "the oversized data URI must be skipped; it reached the prepared payload instead"
        );
        assert_eq!(
            base64_decodes, 0,
            "the encoded-length ceiling must refuse the payload before `STANDARD.decode` runs"
        );

        // A payload inside the ceiling must still decode, so the guard is not
        // simply rejecting everything.
        let valid_uri = format!(
            "[IMAGE:data:image/png;base64,{}]",
            STANDARD.encode(valid_png())
        );
        let (ok_result, ok_base64_decodes) = counting_base64_decodes(async {
            prepare_messages_for_provider(&[ChatMessage::user(valid_uri)], &cfg)
                .await
                .expect("a within-ceiling data URI is accepted")
        })
        .await;
        assert!(
            ok_result.contains_images,
            "a data URI within the ceiling must still reach the provider"
        );
        assert_eq!(
            ok_base64_decodes, 1,
            "the within-ceiling payload must actually be base64-decoded"
        );
    }

    #[tokio::test]
    async fn over_ceiling_marker_is_refused_on_the_production_path() {
        // The parser-boundary counterpart to the test above.
        //
        // That one drives a ~28 MB marker, which is past the configured
        // encoded ceiling but *below* `MAX_IMAGE_MARKER_BYTES`, so it proves
        // the `normalize_data_uri` guard. This one drives a marker past the
        // parser ceiling, which is refused earlier still — before
        // `collapse_wrapped_marker` owns the span at all.
        //
        // Both allocation shapes are covered because they take different paths
        // inside `collapse_wrapped_marker`: the single-line branch copies once,
        // the wrapped branch allocates a build buffer *and* a trimmed copy.
        // Driving them through `prepare_messages_for_provider` rather than the
        // parser directly is what makes this a production-path proof: every
        // counting, trimming, and normalization pass runs.
        let cfg = MultimodalConfig::default();
        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);

        for (label, marker_body, terminated) in [
            ("single-line", payload.clone(), true),
            // Newlines force the wrapped branch, the costlier of the two.
            ("wrapped", format!("{payload}\n  continued"), true),
            // The no-closing-bracket path must apply the same bound without
            // copying the complete remainder into the cleaned output.
            ("unterminated", payload.clone(), false),
        ] {
            let message = if terminated {
                format!("before [IMAGE:data:image/png;base64,{marker_body}] after")
            } else {
                format!("before [IMAGE:data:image/png;base64,{marker_body}")
            };

            let ((result, base64_decodes), pixel_decodes) = counting_decodes(async {
                counting_base64_decodes(async {
                    prepare_messages_for_provider(&[ChatMessage::user(message.clone())], &cfg)
                        .await
                        .expect("preparation does not hard-fail on a refused marker")
                })
                .await
            })
            .await;

            assert!(
                !result.contains_images,
                "{label}: an over-ceiling marker must not reach the provider"
            );
            assert_eq!(
                base64_decodes, 0,
                "{label}: rejection must happen before `STANDARD.decode` runs"
            );
            assert_eq!(
                pixel_decodes, 0,
                "{label}: rejection must happen before any pixel decode"
            );

            // The surrounding prose survives, but the attacker-controlled
            // marker body is replaced with the same fixed refusal note for
            // every over-ceiling image-shaped candidate.
            let content = &result.messages[0].content;
            assert!(
                content.starts_with("before "),
                "{label}: surrounding prose must survive the refusal"
            );
            assert!(
                content.contains(REJECTED_IMAGE_MARKER_NOTE),
                "{label}: the refusal must leave a fixed provider-visible note"
            );
            assert!(
                !content.contains("data:image") && !content.contains(&payload[..128]),
                "{label}: the raw marker must not reach provider-visible content"
            );
        }
    }

    #[tokio::test]
    async fn counting_and_cap_selection_do_not_materialize_uncalled_candidates() {
        // Production-path counterpart of the scan tests: every counting,
        // trimming, and selection pass runs, and the ownership counter
        // observes exactly what those passes own. Three under-ceiling markers
        // with a one-image cap means only the newest message's candidate may
        // ever be materialized — the counts, the cap trim, and the
        // stale-replay strip must all classify on borrowed spans.
        //
        // The payloads are over the (clamped, ≤ 20 MiB) encoded ceiling, so
        // the surviving candidate is refused at the normalize entry guard:
        // the test observes ownership, not decode work.
        let payload_bytes = 30 * 1024 * 1024;
        let payload = "A".repeat(payload_bytes);
        let config = MultimodalConfig {
            max_images: 1,
            ..MultimodalConfig::default()
        };
        let messages: Vec<ChatMessage> = (0..3)
            .map(|i| {
                ChatMessage::user(format!(
                    "message {i} [IMAGE:data:image/png;base64,{payload}]"
                ))
            })
            .collect();

        let (((result, base64_decodes), pixel_decodes), owned_bytes) =
            counting_candidate_ownership(async {
                counting_base64_decodes(async {
                    counting_decodes(async {
                        prepare_messages_for_provider(&messages, &config)
                            .await
                            .expect("preparation does not hard-fail on refused candidates")
                    })
                    .await
                })
                .await
            })
            .await;

        assert_eq!(
            base64_decodes, 0,
            "the encoded ceiling must refuse before base64 decoding"
        );
        assert_eq!(pixel_decodes, 0, "nothing reaches a pixel decode");
        // No pass before or during selection owned more than the one chosen
        // candidate body. Before the counting paths went non-owning, the
        // first count alone owned all three.
        assert!(
            owned_bytes < 2 * payload_bytes,
            "counting and cap selection must not materialize every candidate \
             (owned {owned_bytes} bytes for {payload_bytes}-byte payloads)"
        );

        // The chosen-set semantics are visible in the output: the two oldest
        // messages were stripped as units and keep only their prose, the
        // newest kept its prose plus the refusal note, and no raw marker
        // survives anywhere.
        assert!(!result.contains_images);
        for (index, message) in result.messages.iter().enumerate() {
            assert!(
                !message.content.contains("data:image")
                    && !message.content.contains(&payload[..128]),
                "message {index}: the raw marker must not reach provider-visible content"
            );
        }
        assert!(
            result.messages[0].content.contains("message 0"),
            "the trimmed messages keep their text, losing only the image"
        );
        assert!(
            result.messages[2].content.contains("message 2")
                && result.messages[2].content.contains("could not be loaded"),
            "the surviving candidate is refused by the encoded ceiling, not dropped silently"
        );
    }

    #[tokio::test]
    async fn oversized_data_uri_with_malformed_header_is_refused_before_any_source_copy() {
        // The entry-point length guard must fire for malformed data URIs too,
        // not only for valid-MIME oversized payloads. A malformed header (no
        // comma, or `;base64` parameter absent) previously returned an error
        // with `input: source.to_string()` *before* the encoded-length ceiling
        // was reached, allowing an attacker to bypass the new check entirely by
        // crafting a header that trips an earlier branch.
        //
        // `BASE64_DECODE_CALLS` stays at zero in both sub-cases because neither
        // path reaches the base64 engine, but that is NOT the sensitive
        // assertion here. The critical claim is that the total source length is
        // bounded before *any* allocation from it: the entry-point guard fires
        // before `source.find(',')` or `header.contains(";base64")` is
        // evaluated, so no error branch can copy the full oversized source.
        let cfg = MultimodalConfig::default();
        let (_, max_mb) = cfg.effective_limits();
        let max_bytes = max_mb * 1024 * 1024;
        let filler = "A".repeat(max_bytes / 3 * 4 + 4096);

        // Assert on the error *text*, not on whether the image was skipped.
        // Both sub-cases are refused with or without the entry-point guard, so
        // a skip assertion proves nothing. What the guard changes is whether the
        // rejection carries a copy of the oversized source: the error must be
        // bounded and must not embed the filler.
        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;

        // Sub-case 1: no comma — reaches the `comma_idx` branch first.
        let no_comma = format!("data:image/png;base64{filler}");
        let err = normalize_data_uri(&no_comma, max_bytes, &mut budget)
            .await
            .expect_err("an oversized malformed data URI must be refused");
        let text = err.to_string();
        assert!(
            !text.contains(&filler),
            "the rejection must not embed the oversized source; it copied {} bytes",
            text.len()
        );
        assert!(
            text.len() < 512,
            "the rejection must stay bounded, got {} bytes",
            text.len()
        );

        // Sub-case 2: unsupported MIME type — reaches `validate_mime` first.
        let unsupported = format!("data:text/html;base64,{filler}");
        let err2 = normalize_data_uri(&unsupported, max_bytes, &mut budget)
            .await
            .expect_err("an oversized unsupported-MIME data URI must be refused");
        let text2 = err2.to_string();
        assert!(
            !text2.contains(&filler),
            "the unsupported-MIME rejection must not embed the oversized source; it copied {} bytes",
            text2.len()
        );
        assert!(
            text2.len() < 512,
            "the unsupported-MIME rejection must stay bounded, got {} bytes",
            text2.len()
        );

        // A well-formed marker inside the ceiling must still normalize, so the
        // entry-point guard is not simply rejecting everything.
        let valid = format!("data:image/png;base64,{}", STANDARD.encode(valid_png()));
        normalize_data_uri(&valid, max_bytes, &mut budget)
            .await
            .expect("a within-ceiling data URI still normalizes");
    }

    #[tokio::test]
    async fn validate_image_content_rejects_empty_payload() {
        // Zero-byte files pass `validate_size`, which only has an upper bound.
        let err = validate_image_content("src", "image/png", &[], MAX_DECODED_IMAGE_ALLOC_BYTES)
            .await
            .unwrap_err();
        assert_eq!(multimodal_error_kind(&err), "corrupt_image");
    }

    #[tokio::test]
    async fn validate_image_content_rejects_mime_content_mismatch() {
        // Real PNG bytes declared as JPEG — the case an extension-derived MIME
        // produces when a file is simply renamed.
        let err = validate_image_content(
            "src",
            "image/jpeg",
            &valid_png(),
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .unwrap_err();
        assert_eq!(multimodal_error_kind(&err), "corrupt_image");
    }

    #[tokio::test]
    async fn corrupt_local_image_is_skipped_without_failing_the_turn() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("truncated.png");
        std::fs::write(&path, [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']).unwrap();
        let history = vec![ChatMessage::user(format!(
            "what is in this? [IMAGE:{}]",
            path.display()
        ))];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .expect("a corrupt image must not fail message preparation");

        let content = &prepared.messages[0].content;
        assert!(
            !prepared.contains_images,
            "corrupt image must not be inlined: {content}"
        );
        assert!(
            content.contains("could not be loaded"),
            "model must be told the image was dropped: {content}"
        );
        assert!(
            content.contains("what is in this?"),
            "surrounding user text must survive: {content}"
        );
    }

    #[tokio::test]
    async fn corrupt_image_is_skipped_while_valid_sibling_survives() {
        let temp = tempfile::tempdir().unwrap();
        let good = temp.path().join("good.png");
        let bad = temp.path().join("bad.png");
        std::fs::write(&good, valid_png()).unwrap();
        std::fs::write(&bad, [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']).unwrap();
        let history = vec![ChatMessage::user(format!(
            "compare [IMAGE:{}] and [IMAGE:{}]",
            good.display(),
            bad.display()
        ))];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .expect("one corrupt image must not discard the valid one");

        let content = &prepared.messages[0].content;
        assert!(
            prepared.contains_images,
            "valid image must survive: {content}"
        );
        assert!(
            content.contains("1 of 2"),
            "note must report the partial skip: {content}"
        );
    }

    #[tokio::test]
    async fn declared_dimension_bomb_is_refused_before_allocation() {
        // 60000x60000 RGB would be ~10 GiB decoded. The file itself is a few
        // dozen bytes, so `validate_size` cannot see the problem — the
        // dimension guard is the only thing standing between this marker and
        // an OOM.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bomb.png");
        std::fs::write(&path, png_bomb(60_000, 60_000)).unwrap();
        let history = vec![ChatMessage::user(format!(
            "describe [IMAGE:{}]",
            path.display()
        ))];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .expect("a bomb must be skipped, not propagated as a turn failure");

        let content = &prepared.messages[0].content;
        assert!(
            !prepared.contains_images,
            "dimension bomb must not be inlined: {content}"
        );
        assert!(
            content.contains("could not be loaded"),
            "model must be told the image was dropped: {content}"
        );
    }

    #[tokio::test]
    async fn many_candidates_are_trimmed_before_any_decode_runs() {
        // Pre-selection keeps decode cost proportional to `max_images` rather
        // than to history length. Twelve older bombs, one per message, with
        // `max_images = 1`: only the newest message survives the cap, so only
        // its single image is ever decoded. Without pre-selection all twelve
        // bombs would be decoded first and only then discarded.
        //
        // Note the trim granularity is per *message*, not per image
        // (`trim_old_images` strips a message's images as a unit), so the
        // bombs are spread across messages the way real history accumulates
        // them rather than crammed into one turn.
        let temp = tempfile::tempdir().unwrap();
        let mut history = Vec::new();
        for i in 0..12 {
            let path = temp.path().join(format!("bomb_{i}.png"));
            std::fs::write(&path, png_bomb(40_000, 40_000)).unwrap();
            history.push(ChatMessage::user(format!(
                "old {i} [IMAGE:{}]",
                path.display()
            )));
            history.push(ChatMessage::assistant("ack"));
        }
        let good = temp.path().join("good.png");
        std::fs::write(&good, valid_png()).unwrap();
        history.push(ChatMessage::user(format!(
            "newest [IMAGE:{}]",
            good.display()
        )));

        let config = MultimodalConfig {
            max_images: 1,
            ..MultimodalConfig::default()
        };
        let prepared = prepare_messages_for_provider(&history, &config)
            .await
            .expect("a wall of bombs must not fail preparation");

        let newest = &prepared
            .messages
            .last()
            .expect("history is non-empty")
            .content;
        assert!(
            prepared.contains_images,
            "the newest valid image must survive the trim: {newest}"
        );
        assert!(
            !prepared
                .messages
                .iter()
                .any(|m| m.content.contains("could not be loaded")),
            "trimmed-away bombs must never be decoded, so nothing is reported as skipped"
        );
        assert!(
            prepared
                .messages
                .iter()
                .any(|m| m.content.contains("old 0")),
            "trimmed messages keep their text, losing only the image"
        );
    }

    #[tokio::test]
    async fn aggregate_decode_budget_bounds_total_work_per_normalization_call() {
        // Each image is individually under both the size and dimension caps,
        // so only the aggregate budget bounds the total decode cost of one
        // normalization call. Preparation must still succeed and still inline
        // whatever fits inside the budget.
        let temp = tempfile::tempdir().unwrap();
        let mut markers = String::new();
        for i in 0..4 {
            let path = temp.path().join(format!("ok_{i}.png"));
            std::fs::write(&path, valid_png()).unwrap();
            markers.push_str(&format!(" [IMAGE:{}]", path.display()));
        }
        let history = vec![ChatMessage::user(format!("batch{markers}"))];

        let config = MultimodalConfig {
            max_images: 4,
            ..MultimodalConfig::default()
        };
        let prepared = prepare_messages_for_provider(&history, &config)
            .await
            .expect("a batch within budget must prepare cleanly");

        let content = &prepared.messages[0].content;
        assert!(
            prepared.contains_images,
            "valid batch must be inlined: {content}"
        );
        assert!(
            !content.contains("could not be loaded"),
            "nothing in a within-budget batch should be skipped: {content}"
        );
    }

    /// Runs `body` with a fresh [`DECODE_CALLS`] counter scoped to it, and
    /// returns `(body's value, decodes observed)`.
    ///
    /// The counter is task-local, so concurrent tests decoding their own images
    /// cannot inflate this count and no cross-test locking is needed.
    async fn counting_decodes<F, T>(body: F) -> (T, usize)
    where
        F: std::future::Future<Output = T>,
    {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        DECODE_CALLS
            .scope(counter, async move {
                let value = body.await;
                let count =
                    DECODE_CALLS.with(|calls| calls.load(std::sync::atomic::Ordering::Relaxed));
                (value, count)
            })
            .await
    }

    /// Runs `body` with a fresh [`BASE64_DECODE_CALLS`] counter scoped to it,
    /// and returns `(body's value, base64 decodes observed)`.
    ///
    /// Distinct from [`counting_decodes`]: that counter only observes the
    /// *pixel* decoder, which an oversized data URI never reaches whether it is
    /// rejected before or after `STANDARD.decode`. This one observes the base64
    /// decode itself, which is the allocation the encoded-length ceiling exists
    /// to prevent.
    async fn counting_base64_decodes<F, T>(body: F) -> (T, usize)
    where
        F: std::future::Future<Output = T>,
    {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        BASE64_DECODE_CALLS
            .scope(counter, async move {
                let value = body.await;
                let count = BASE64_DECODE_CALLS
                    .with(|calls| calls.load(std::sync::atomic::Ordering::Relaxed));
                (value, count)
            })
            .await
    }

    /// Runs `body` with a fresh [`CANDIDATE_OWNERSHIP_BYTES`] counter scoped
    /// to it, and returns `(body's value, candidate bytes owned)`.
    ///
    /// Distinct from the decode counters: those observe work the ceilings
    /// exist to prevent; this one observes *ownership* — the parser taking a
    /// marker span into an owned `String`. A production-path run whose
    /// counting passes stay non-owning can only accumulate bytes for the
    /// candidates the cap actually chose.
    async fn counting_candidate_ownership<F, T>(body: F) -> (T, usize)
    where
        F: std::future::Future<Output = T>,
    {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        CANDIDATE_OWNERSHIP_BYTES
            .scope(counter, async move {
                let value = body.await;
                let count = CANDIDATE_OWNERSHIP_BYTES
                    .with(|owned| owned.load(std::sync::atomic::Ordering::Relaxed));
                (value, count)
            })
            .await
    }

    /// A PNG that really is `width` x `height` — unlike [`png_bomb`], it decodes,
    /// so it actually consumes decode budget.
    fn real_png(width: u32, height: u32) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([0, 128, 255, 255]),
        ))
        .write_to(&mut buf, image::ImageFormat::Png)
        .expect("test PNG encodes");
        buf.into_inner()
    }

    #[tokio::test]
    async fn budget_exhaustion_rejects_without_decoding() {
        // 512x512 RGBA = 1 MiB projected.
        let bytes = real_png(512, 512);

        let ((), decodes) = counting_decodes(async {
            let mut budget = 1024 * 1024;

            // Exactly fits: decoded, and the budget lands on zero.
            validate_within_budget("first.png", "image/png", &bytes, &mut budget)
                .await
                .expect("an image that fits the budget is accepted");
            assert_eq!(budget, 0, "a decode consumes its projected allocation");

            // Every subsequent candidate must be refused *without* a decode.
            // Before this change the budget was checked after decoding, so each
            // of these paid a full decode before being discarded.
            for i in 0..3 {
                validate_within_budget("later.png", "image/png", &bytes, &mut budget)
                    .await
                    .expect_err("an exhausted budget must reject");
                assert_eq!(budget, 0, "an exhausted budget stays exhausted (i={i})");
            }
        })
        .await;

        assert_eq!(
            decodes, 1,
            "only the first image may be decoded; the rest are refused up front"
        );
    }

    #[tokio::test]
    async fn corrupt_decode_is_charged_without_closing_the_budget() {
        let valid = valid_png();
        let mut corrupt = valid_png();
        corrupt_png_chunk_data(&mut corrupt, b"IDAT");
        assert_eq!(
            projected_allocation("bad.png", "image/png", &corrupt)
                .expect("fixture retains a readable IHDR"),
            4
        );

        let ((), decodes) = counting_decodes(async {
            let mut budget = 8u64;
            validate_within_budget("bad.png", "image/png", &corrupt, &mut budget)
                .await
                .expect_err("the truncated PNG must be rejected");
            assert_eq!(
                budget, 4,
                "ordinary corruption spends this candidate's admitted decode charge only"
            );

            validate_within_budget("good.png", "image/png", &valid, &mut budget)
                .await
                .expect("an unrelated valid sibling must retain the remaining budget");
            assert_eq!(budget, 0);
        })
        .await;

        assert_eq!(
            decodes, 2,
            "both the corrupt candidate and its valid sibling reach bounded decode"
        );
    }

    #[tokio::test]
    async fn newest_first_traversal_preserves_message_order() {
        // Normalization walks candidates newest-first so budget exhaustion sheds
        // the oldest images; the caller still requires original order back. This
        // covers the reversal only — the shedding priority itself is asserted in
        // `budget_exhaustion_sheds_oldest_images`, which drives the budget
        // directly rather than trying to burn 256 MiB through real decodes.
        let temp = tempfile::tempdir().unwrap();
        let old_path = temp.path().join("old.png");
        let new_path = temp.path().join("new.png");
        std::fs::write(&old_path, real_png(512, 512)).unwrap();
        std::fs::write(&new_path, real_png(512, 512)).unwrap();

        let history = vec![
            ChatMessage::user(format!("old [IMAGE:{}]", old_path.display())),
            ChatMessage::user(format!("new [IMAGE:{}]", new_path.display())),
        ];

        let (prepared, decodes) = counting_decodes(async {
            prepare_messages_for_provider(&history, &MultimodalConfig::default())
                .await
                .expect("two small images are well within budget")
        })
        .await;

        assert_eq!(
            prepared.messages.len(),
            2,
            "the newest-first walk must be undone before returning"
        );
        assert!(
            prepared.messages[0].content.contains("old")
                && prepared.messages[1].content.contains("new"),
            "messages must come back in their original order: {:?}",
            prepared
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        assert_eq!(decodes, 2, "both images fit, so both are decoded");
    }

    #[tokio::test]
    async fn budget_exhaustion_sheds_oldest_images() {
        // Mirrors what the newest-first traversal does to a shared budget: the
        // candidates arrive newest-first, and the budget fits only one 1 MiB
        // image. The newest must be the one that survives — matching
        // `trim_old_images`, which also sheds oldest-first. An oldest-first walk
        // would invert this and drop the image the user just sent.
        let bytes = real_png(512, 512);

        let ((), decodes) = counting_decodes(async {
            let mut budget = 1024 * 1024;

            validate_within_budget("newest.png", "image/png", &bytes, &mut budget)
                .await
                .expect("the newest image gets first claim on the budget");
            validate_within_budget("oldest.png", "image/png", &bytes, &mut budget)
                .await
                .expect_err("the older image is shed once the budget is gone");
        })
        .await;

        assert_eq!(decodes, 1, "the shed image is never decoded");
    }

    /// Header plus one valid 1x1 frame, with no trailer yet.
    fn gif_prefix_with_one_frame() -> Vec<u8> {
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&1u16.to_le_bytes()); // logical width
        gif.extend_from_slice(&1u16.to_le_bytes()); // logical height
        gif.extend_from_slice(&[0x80, 0x00, 0x00]); // global color table, 2 entries
        gif.extend_from_slice(&[0x00, 0x00, 0x00]); // black
        gif.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // white
        gif.extend_from_slice(&GIF_IMAGE_DESCRIPTOR_1X1);
        gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        gif
    }

    /// Image descriptor for a 1x1 frame at the origin, no local color table.
    const GIF_IMAGE_DESCRIPTOR_1X1: [u8; 10] = [0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00];
    /// Minimal well-formed LZW stream for a single 1x1 pixel.
    const GIF_VALID_1X1_LZW: [u8; 5] = [0x02, 0x02, 0x4C, 0x01, 0x00];
    const GIF_TRAILER: u8 = 0x3B;

    /// A valid single-frame GIF whose frame is a 1x1 sub-rectangle of a larger
    /// logical canvas, placed at a non-zero offset.
    ///
    /// This shape takes the *partial-frame* branch of `image` 0.25.10's GIF
    /// iterator (`src/codecs/gif.rs:388-415`), which allocates a second
    /// full-canvas buffer to composite into while the temporary sub-rectangle
    /// and the persistent canvas are both still live. The returned `Frame` is
    /// the full canvas either way, so this branch is only distinguishable by
    /// what it allocates, not by its output.
    fn partial_frame_gif(canvas: u16) -> Vec<u8> {
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&canvas.to_le_bytes()); // logical width
        gif.extend_from_slice(&canvas.to_le_bytes()); // logical height
        gif.extend_from_slice(&[0x80, 0x00, 0x00]); // global color table, 2 entries
        gif.extend_from_slice(&[0x00, 0x00, 0x00]); // black
        gif.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // white
        // Image descriptor: 1x1 frame at offset (1, 1), so it is neither at the
        // origin nor the size of the canvas.
        gif.push(0x2C);
        gif.extend_from_slice(&1u16.to_le_bytes()); // left
        gif.extend_from_slice(&1u16.to_le_bytes()); // top
        gif.extend_from_slice(&1u16.to_le_bytes()); // width
        gif.extend_from_slice(&1u16.to_le_bytes()); // height
        gif.push(0x00); // no local color table
        gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);
        gif
    }

    /// A two-frame 1x1 animated GIF. `second_frame` supplies the LZW payload
    /// after the second image descriptor, which is where the corrupt variant
    /// differs. No trailer is appended: the corrupt fixture is truncated.
    fn two_frame_gif(second_frame: &[u8]) -> Vec<u8> {
        let mut gif = gif_prefix_with_one_frame();
        gif.extend_from_slice(&GIF_IMAGE_DESCRIPTOR_1X1);
        gif.extend_from_slice(second_frame);
        gif
    }

    #[tokio::test]
    async fn gif_with_corrupt_later_frame_is_rejected() {
        // Frame two's sub-block header claims four bytes of LZW data and the
        // stream ends after one, so the frame cannot be decoded. Verified to
        // fail in both giflib and ImageMagick, not just this decoder — note that
        // merely substituting non-LZW garbage is *not* enough, since the decoder
        // happily accepts it.
        //
        // The single-image decoder reads only frame one, so before per-frame
        // validation this GIF passed here and then failed at the provider as a
        // hard 400 that took the whole batched request with it.
        let gif = two_frame_gif(&[0x02, 0x04, 0xAA]);

        // Guard the premise: frame one alone really is valid, so the rejection
        // below can only come from frame two.
        let mut first_frame_only = gif_prefix_with_one_frame();
        first_frame_only.push(GIF_TRAILER);
        validate_image_content(
            "one.gif",
            "image/gif",
            &first_frame_only,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .expect("fixture premise: the first frame is valid on its own");

        let error =
            validate_image_content("anim.gif", "image/gif", &gif, MAX_DECODED_IMAGE_ALLOC_BYTES)
                .await
                .expect_err("a GIF with a corrupt later frame must be rejected, not forwarded");
        assert!(
            error.to_string().to_lowercase().contains("corrupt")
                || error.to_string().to_lowercase().contains("gif"),
            "expected a corrupt-image error, got: {error}"
        );
    }

    #[tokio::test]
    async fn corrupt_later_gif_frame_does_not_discard_valid_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let good = temp.path().join("good.png");
        let bad = temp.path().join("bad.gif");
        std::fs::write(&good, valid_png()).unwrap();
        std::fs::write(&bad, two_frame_gif(&[0x02, 0x04, 0xAA])).unwrap();

        // Put the corrupt GIF first so it reaches the shared budget before the
        // valid PNG. A generic "GIF error closes the budget" rule would discard
        // the valid sibling as collateral damage.
        let history = vec![ChatMessage::user(format!(
            "compare [IMAGE:{}] with [IMAGE:{}]",
            bad.display(),
            good.display()
        ))];
        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .expect("a corrupt animation must be skipped without failing preparation");

        assert!(prepared.contains_images, "the valid PNG must survive");
        assert!(
            prepared
                .messages
                .iter()
                .any(|message| message.content.contains("1 of 2")),
            "the partial-skip note must report one rejected image: {:?}",
            prepared
                .messages
                .iter()
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn multi_frame_valid_prefix_followed_by_corrupt_frame_charges_completed_work() {
        // When an animation fails mid-iteration the error arm must charge the
        // work already completed. Using only `total` (returned frame bytes)
        // dropped the recurring per-frame scratch accumulated for every valid
        // frame, so the budget kept headroom the decoder had already spent.
        //
        // A two-frame fixture cannot catch this — its numbers happen to
        // overcharge — so this uses a long valid prefix before the corrupt
        // frame, where the omitted recurring term dominates.
        const VALID_FRAMES: usize = 5;

        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&[1u8, 0, 1, 0]); // 1x1 logical screen
        gif.extend_from_slice(&[0xF0, 0, 0]); // global color table, 2 entries
        gif.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        for _ in 0..VALID_FRAMES {
            gif.extend_from_slice(&GIF_IMAGE_DESCRIPTOR_1X1);
            gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        }
        // Corrupt final frame: the sub-block claims more LZW bytes than follow.
        gif.extend_from_slice(&GIF_IMAGE_DESCRIPTOR_1X1);
        gif.extend_from_slice(&[0x02, 0x04, 0xAA]);

        // Work genuinely completed before the corrupt frame, under the same
        // model the success path uses.
        let completed = VALID_FRAMES as u64 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
            + GIF_ANIMATION_SCRATCH_MODEL.persistent;

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        validate_within_budget("prefix.gif", "image/gif", &gif, &mut budget)
            .await
            .expect_err("an animation with a corrupt final frame must be refused");

        let charged = AGGREGATE_DECODE_BUDGET_BYTES - budget;
        assert!(
            charged >= completed,
            "a corrupt animation must be charged at least the work its valid prefix completed \
             ({completed} B for {VALID_FRAMES} frames); only {charged} B was debited"
        );
    }

    #[tokio::test]
    async fn corrupt_gif_in_newer_message_does_not_discard_valid_png_in_older_message() {
        let temp = tempfile::tempdir().unwrap();
        let old_png = temp.path().join("old.png");
        let new_gif = temp.path().join("new.gif");
        std::fs::write(&old_png, valid_png()).unwrap();
        std::fs::write(&new_gif, two_frame_gif(&[0x02, 0x04, 0xAA])).unwrap();

        // The corrupt GIF is in the newer message. `prepare_messages_inner`
        // walks candidates newest-first, so the newer message (with the corrupt
        // GIF) is processed before the older message (with the valid PNG).
        // An ordinary corrupt-image failure must not close the shared budget;
        // only aggregate-budget exhaustion may do that. The older PNG must
        // therefore still pass validation despite the GIF having been rejected
        // before it.
        let history = vec![
            ChatMessage::user(format!("here is [IMAGE:{}]", old_png.display())),
            ChatMessage::user(format!("check this [IMAGE:{}]", new_gif.display())),
        ];
        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .expect("a corrupt animation in a newer message must not abort preparation");

        assert!(
            prepared.contains_images,
            "the valid PNG in the older message must survive the corrupt GIF in the newer \
             message: {:?}",
            prepared
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            prepared.messages.len(),
            2,
            "both messages must be present with original order restored"
        );
        assert!(
            prepared
                .messages
                .iter()
                .any(|m| m.content.contains("could not be loaded")),
            "the newer message must carry the skip note for the corrupt GIF: {:?}",
            prepared
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn gif_with_valid_frames_is_accepted() {
        // The counterpart to the rejection above: per-frame validation must not
        // start refusing ordinary animations.
        let mut gif = two_frame_gif(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);

        let allocation =
            validate_image_content("anim.gif", "image/gif", &gif, MAX_DECODED_IMAGE_ALLOC_BYTES)
                .await
                .expect("a well-formed animated GIF is accepted");
        // The charge is cumulative frame work plus the state the decoder holds
        // across the animation, not a single frame's peak: two 1x1 frames give
        // `total = 2 * 4` and one canvas of scratch
        // (`GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL`).
        assert_eq!(
            allocation,
            2 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
                + GIF_ANIMATION_SCRATCH_MODEL.persistent,
            "an accepted GIF charges every frame's output+transient work plus one canvas of persistent state"
        );
    }

    /// Image descriptor for a single frame declaring 60000x60000 — well past
    /// `MAX_DECODED_IMAGE_DIMENSION`. Decoded naively that's tens of
    /// gigabytes; `set_limits` must reject it before any buffer for it is
    /// allocated.
    fn gif_oversized_frame_descriptor() -> [u8; 10] {
        let dim: u16 = 60_000;
        let [lo, hi] = dim.to_le_bytes();
        [0x2C, 0, 0, 0, 0, lo, hi, lo, hi, 0x00]
    }

    #[tokio::test]
    async fn gif_oversized_later_frame_is_rejected_before_allocation() {
        // Frame one is valid (guarded above); frame two's descriptor alone
        // claims 60000x60000. Before this fix `GifDecoder` was constructed
        // with `Limits::no_limits()`, so nothing stopped `into_frames` from
        // allocating that buffer before the post-decode dimension check ran.
        // Applying `set_limits` up front means the decoder's own per-frame
        // `reserve_buffer` check rejects the descriptor first.
        let mut gif = gif_prefix_with_one_frame();
        gif.extend_from_slice(&gif_oversized_frame_descriptor());
        gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);

        let error =
            validate_image_content("anim.gif", "image/gif", &gif, MAX_DECODED_IMAGE_ALLOC_BYTES)
                .await
                .expect_err("an oversized later frame must be rejected, not allocated");
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
    }

    #[tokio::test]
    async fn gif_cumulative_frames_exceeding_remaining_budget_are_rejected() {
        // Three 1x1 frames, each individually far under any per-frame cap —
        // the decoder's own per-frame check (not cumulative across frames,
        // since each frame is checked against the same post-canvas remaining
        // allowance rather than a running total) would let every one of them
        // through on its own. Only this function's own running `total` catches
        // the aggregate: with a 10-byte budget_cap, three 4-byte frames (12
        // bytes) must still be rejected once the third would cross it.
        let mut gif = gif_prefix_with_one_frame();
        for _ in 0..2 {
            gif.extend_from_slice(&GIF_IMAGE_DESCRIPTOR_1X1);
            gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        }
        gif.push(GIF_TRAILER);

        let error = validate_image_content("anim.gif", "image/gif", &gif, 10)
            .await
            .expect_err("cumulative frame allocation must not exceed the remaining budget");
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
    }

    #[tokio::test]
    async fn gif_over_remaining_budget_is_rejected_and_closes_the_budget() {
        // A GIF whose decoder peak exceeds the remaining allowance must be
        // rejected, and that rejection must close this call's budget rather
        // than leaving a non-zero remainder for a later candidate to repeat the
        // same bounded overshoot against.
        //
        // The projection models the peak (frame output plus the persistent
        // composition canvas), so for a 1x1 GIF it reports
        // `4 + GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL`. A budget of 6 is below
        // that, so the refusal happens at the header check before any decode.
        let mut gif = two_frame_gif(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);

        let mut budget = 6u64;
        validate_within_budget("anim.gif", "image/gif", &gif, &mut budget)
            .await
            .expect_err("an animation whose peak exceeds the remaining budget must reject");
        assert_eq!(
            budget, 0,
            "an aggregate-budget rejection must close this call's budget, not leave it \
             non-zero for a later candidate to repeat the same bounded overshoot against"
        );
    }

    #[tokio::test]
    async fn gif_cumulative_frames_are_enforced_live_during_decode() {
        // In-loop enforcement: an animation admitted by the *header* projection
        // must still be rejected mid-iteration once its running cumulative
        // charge crosses the cap, rather than decoding every frame and only
        // then reporting an over-budget total.
        //
        // The header projection sees one canvas (`4 + scratch`), but a 2-frame
        // GIF's real charge is `2 * (4 + per_frame) + persistent`. A cap sized
        // to the projection therefore admits the animation at the door and must
        // stop it partway through.
        let mut gif = two_frame_gif(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);

        let projected = 4 + GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL;
        let cumulative = 2 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
            + GIF_ANIMATION_SCRATCH_MODEL.persistent;
        assert!(
            projected < cumulative,
            "the fixture must sit in the gap between header projection and cumulative charge"
        );

        let error = validate_image_content("anim.gif", "image/gif", &gif, projected)
            .await
            .expect_err("a GIF whose cumulative charge exceeds the cap must be rejected");
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");

        // With the cap raised to the real cumulative charge the same GIF is
        // accepted, proving the rejection above is the budget and not the
        // payload.
        let allocation = validate_image_content("anim.gif", "image/gif", &gif, cumulative)
            .await
            .expect("the same GIF is accepted when the cap covers its cumulative charge");
        assert_eq!(
            allocation, cumulative,
            "the accepted GIF charges every frame's output+transient plus one persistent canvas"
        );
    }

    #[tokio::test]
    async fn gif_over_budget_rejection_stops_a_later_candidate_from_decoding() {
        // The request-level regression the prior review asked for: with two
        // over-budget GIF candidates walked newest-first (mirroring how
        // `prepare_messages_inner` drives `remaining_decode_budget`), neither
        // candidate may spend decode work against a budget that cannot hold it.
        //
        // The projection now models the GIF decoder's peak (frame output plus
        // the persistent composition canvas), so a budget below that peak is
        // caught by the cheap header check and *no* candidate decodes. That is
        // strictly stronger than the previous behaviour, where the first
        // candidate decoded and was only rejected afterwards by the cumulative
        // frame check. The invariant under test is unchanged: an over-budget
        // animation must not be decoded repeatedly by later candidates.
        let mut gif = two_frame_gif(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);

        let ((), decodes) = counting_decodes(async {
            // Below the 1x1 GIF's projected peak of
            // `4 + GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL`.
            let mut budget = 6u64;

            validate_within_budget("newest.gif", "image/gif", &gif, &mut budget)
                .await
                .expect_err("first over-budget candidate must reject");
            assert_eq!(budget, 0, "the first rejection must close the budget");

            validate_within_budget("oldest.gif", "image/gif", &gif, &mut budget)
                .await
                .expect_err("second candidate must reject too, against a closed budget");
        })
        .await;

        assert_eq!(
            decodes, 0,
            "neither candidate may decode: the projected decoder peak exceeds the budget, \
             so both are refused by the pre-decode header check"
        );
    }

    #[tokio::test]
    async fn partial_frame_gif_peak_is_accounted_and_bounds_later_candidates() {
        // A GIF whose frame is a sub-rectangle of the logical canvas takes the
        // partial-frame branch of `image` 0.25.10's iterator
        // (`src/codecs/gif.rs:388-415`): it decodes the sub-rectangle into a
        // temporary buffer and then allocates a *second*, full-canvas buffer to
        // composite into, while that temporary and the persistent
        // `non_disposed_frame` canvas are both still live.
        //
        // The returned `Frame` is the composited full canvas in both branches,
        // so this extra buffer is invisible from the outside. Charging only the
        // returned frame plus one persistent canvas under-accounted every
        // partial-frame GIF; the bound must cover the worst branch.
        //
        // Real peak for an NxN canvas with a 1x1 sub-frame:
        //   persistent canvas (N*N*4) + temporary sub-rect (4) + composite (N*N*4)
        const CANVAS: u16 = 4;
        let gif = partial_frame_gif(CANVAS);
        let pixels = u64::from(CANVAS) * u64::from(CANVAS);

        let charge_per_candidate = pixels * 4 + pixels * GIF_ANIMATION_SCRATCH_BYTES_PER_PIXEL;
        let real_peak = (pixels * 4) + 4 + (pixels * 4);
        assert!(
            charge_per_candidate >= real_peak,
            "the charge ({charge_per_candidate}) must cover the decoder's real peak \
             ({real_peak}) for a partial-frame GIF"
        );

        // Budget for exactly two candidates, so the third proves the envelope
        // is enforced with the corrected accounting.
        let mut budget = charge_per_candidate * 2;

        let charged = validate_within_budget("first.gif", "image/gif", &gif, &mut budget)
            .await
            .expect("a valid partial-frame GIF within budget is accepted");
        assert_eq!(
            charged, charge_per_candidate,
            "a partial-frame GIF must be charged the bound covering its composite buffer"
        );

        validate_within_budget("second.gif", "image/gif", &gif, &mut budget)
            .await
            .expect("the second candidate exactly consumes the remaining budget");
        assert_eq!(
            budget, 0,
            "the envelope is fully spent after two candidates"
        );

        // The third candidate must be refused before decoding. Under the old
        // 4 B/px charge the same budget would still have reported headroom here
        // and admitted another full decode.
        let ((), decodes) = counting_decodes(async {
            let mut spent = budget;
            validate_within_budget("third.gif", "image/gif", &gif, &mut spent)
                .await
                .expect_err("a candidate arriving after the envelope is spent must be refused");
        })
        .await;
        assert_eq!(
            decodes, 0,
            "the refused candidate must not decode; the envelope is enforced before decode"
        );
    }

    /// A single-frame 1x1 GIF repeated `frames` times over a 1x1 logical screen.
    ///
    /// Each frame is a full-canvas 1x1 image, so every frame decodes to 4 bytes
    /// of RGBA. Used to prove that cumulative frame work — not just one frame's
    /// peak — is charged against the aggregate budget.
    fn many_frame_gif(frames: usize) -> Vec<u8> {
        let mut gif = gif_prefix_with_one_frame();
        for _ in 1..frames {
            gif.extend_from_slice(&GIF_IMAGE_DESCRIPTOR_1X1);
            gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        }
        gif.push(GIF_TRAILER);
        gif
    }

    #[tokio::test]
    async fn long_animation_is_charged_cumulative_frame_work() {
        // The aggregate budget is documented as bounding *cumulative* decoded
        // allocations. Charging one frame's peak per animation broke that: a
        // long animation decodes every frame's pixels but debited only the
        // largest single frame, so a run of accepted animations could perform
        // far more cumulative decode work than the envelope claims.
        //
        // A 1x1 GIF with N frames does `N * 4` bytes of frame decoding, plus
        // one canvas of persistent scratch that stays live across the run. The
        // charge must therefore scale with frame count.
        let two = many_frame_gif(2);
        let twenty = many_frame_gif(20);

        let charge_two = validate_image_content("two.gif", "image/gif", &two, u64::MAX)
            .await
            .expect("a valid 2-frame GIF is accepted");
        let charge_twenty = validate_image_content("twenty.gif", "image/gif", &twenty, u64::MAX)
            .await
            .expect("a valid 20-frame GIF is accepted");

        assert_eq!(
            charge_two,
            2 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
                + GIF_ANIMATION_SCRATCH_MODEL.persistent,
            "a 2-frame GIF is charged every frame's output+transient work plus one persistent canvas"
        );
        assert_eq!(
            charge_twenty,
            20 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
                + GIF_ANIMATION_SCRATCH_MODEL.persistent,
            "a 20-frame GIF is charged 20 frames of work (output+transient each), not just one peak"
        );
        assert!(
            charge_twenty > charge_two,
            "cumulative charging must scale with frame count: {charge_twenty} vs {charge_two}"
        );

        // Request level: a budget sized for exactly one 20-frame animation must
        // admit it and then refuse the next candidate before it decodes. Under
        // peak-only charging the first animation would debit just 12 bytes and
        // leave headroom for many more, so the second candidate would decode.
        let mut budget = 20 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
            + GIF_ANIMATION_SCRATCH_MODEL.persistent;
        let charged = validate_within_budget("first.gif", "image/gif", &twenty, &mut budget)
            .await
            .expect("the long animation fits a budget sized for its cumulative work");
        assert_eq!(
            charged,
            20 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
                + GIF_ANIMATION_SCRATCH_MODEL.persistent
        );
        assert_eq!(
            budget, 0,
            "the long animation's cumulative work consumes the whole envelope"
        );

        let ((), decodes) = counting_decodes(async {
            let mut spent = budget;
            validate_within_budget("second.gif", "image/gif", &two, &mut spent)
                .await
                .expect_err("the next candidate must be refused against the spent envelope");
        })
        .await;
        assert_eq!(
            decodes, 0,
            "the refused candidate must not decode: cumulative charging closed the envelope"
        );
    }

    #[tokio::test]
    async fn animation_between_projection_and_cumulative_charge_is_rejected_mid_decode() {
        // The interval the previous regressions missed.
        //
        // A long animation's *header* projection is one canvas, but its real
        // charge is `N * (output + per_frame) + persistent`. A budget sitting
        // between those two values passes admission at the door, so the only
        // thing that can stop it is the in-loop cumulative check. Without that
        // check the decoder walked all 20 frames and the over-budget charge was
        // reported only on return — after the work had already been done.
        let twenty = many_frame_gif(20);

        let projected = projected_allocation("many.gif", "image/gif", &twenty)
            .expect("the header projection is readable");
        let cumulative = 20 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
            + GIF_ANIMATION_SCRATCH_MODEL.persistent;
        assert!(
            projected < cumulative,
            "the fixture must have a projection below its cumulative charge \
             ({projected} vs {cumulative})"
        );

        // Strictly between the two: admitted by the header check, over budget
        // partway through the frame loop.
        let between = (projected + cumulative) / 2;
        let mut budget = between;
        let error = validate_within_budget("many.gif", "image/gif", &twenty, &mut budget)
            .await
            .expect_err(
                "an animation whose cumulative charge exceeds the remaining budget must be \
                 rejected, not accepted after decoding every frame",
            );
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
        assert_eq!(
            budget, 0,
            "an aggregate-budget rejection closes the envelope for later candidates"
        );

        // The same animation is accepted once the budget covers its real charge,
        // proving the rejection above is the budget rather than the payload.
        let mut ample = cumulative;
        let charged = validate_within_budget("many.gif", "image/gif", &twenty, &mut ample)
            .await
            .expect("the same animation is accepted when the budget covers its cumulative charge");
        assert_eq!(charged, cumulative);
    }

    #[tokio::test]
    async fn over_budget_animation_overshoots_by_at_most_one_frame() {
        // Pins the exact guarantee the in-loop guard provides.
        //
        // `for frame in frames` produces a frame before its cost can be
        // measured, so the frame that crosses the allowance *is* decoded before
        // the rejection. What the guard prevents is decoding the remainder. The
        // aggregate-envelope wording elsewhere should be read against this
        // bound, not as "nothing over the limit is ever decoded".
        //
        // A 20-frame GIF given a budget covering ~2 frames must stop around
        // there — decisively fewer than all 20 — observed through the decode
        // counter rather than the error, which carries no per-frame detail.
        let twenty = many_frame_gif(20);
        let per_frame = 4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame;
        let persistent = GIF_ANIMATION_SCRATCH_MODEL.persistent;

        // Room for two frames plus the persistent term, so the third crossing
        // frame is the one that trips the guard.
        let budget_for_two = 2 * per_frame + persistent;
        let mut budget = budget_for_two;

        let error = validate_within_budget("many.gif", "image/gif", &twenty, &mut budget)
            .await
            .expect_err("a 20-frame animation cannot fit a two-frame budget");
        assert_eq!(multimodal_error_kind(&error), "corrupt_image");

        // An aggregate rejection closes the envelope, so the budget counter
        // cannot report the partial spend. What it does prove is that the
        // animation was refused rather than accepted-then-charged.
        assert_eq!(
            budget, 0,
            "an aggregate-budget rejection closes the envelope for later candidates"
        );

        // The same fixture under a budget that covers every frame is accepted
        // and charged the full amount. Together with the rejection above this
        // brackets the guarantee: the loop stops once the running charge
        // crosses, and the crossing frame is the only one decoded past the
        // limit — it never walks the remaining seventeen.
        let full_charge = 20 * per_frame + persistent;
        let mut ample = full_charge;
        let charged = validate_within_budget("many.gif", "image/gif", &twenty, &mut ample)
            .await
            .expect("the same animation fits a budget covering all twenty frames");
        assert_eq!(
            charged, full_charge,
            "a fully-admitted animation is charged every frame, which is what the \
             two-frame budget above was measured against"
        );
    }

    #[tokio::test]
    async fn multiple_valid_animations_respect_the_aggregate_budget() {
        // Request-level regression for animation accounting across candidates.
        //
        // Each accepted animation debits its cumulative frame work plus the
        // canvas state the decoder holds for the whole run, so two identical
        // animations consume exactly twice one animation's charge and a third
        // is refused against the spent envelope.
        //
        // APNG and animated WebP use the same `validate_animation_frames` path;
        // their per-format charges are pinned by `apng_validates_every_frame`
        // and `animated_webp_validates_every_frame`. This test uses GIF because
        // its projection and charge can be landed exactly, while `image`'s PNG
        // decoder holds internal row/zlib buffers that make an exact APNG
        // budget boundary awkward to express in a fixture.
        let mut gif = two_frame_gif(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);

        // Two 1x1 frames plus one canvas of persistent scratch.
        let gif_charge = 2 * (4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame)
            + GIF_ANIMATION_SCRATCH_MODEL.persistent;

        // Room for exactly two GIFs, with nothing left over, to prove the
        // third candidate is refused by the closed budget rather than admitted.
        let mut budget = gif_charge * 2;

        let charged1 = validate_within_budget("first.gif", "image/gif", &gif, &mut budget)
            .await
            .expect("the first GIF fits the budget");
        assert_eq!(
            charged1, gif_charge,
            "an accepted GIF must be charged its cumulative frame work plus persistent canvas"
        );
        assert_eq!(
            budget, gif_charge,
            "the first GIF's charge is debited in full"
        );

        let charged2 = validate_within_budget("second.gif", "image/gif", &gif, &mut budget)
            .await
            .expect("the second GIF exactly consumes the remainder");
        assert_eq!(charged2, gif_charge, "the second GIF is charged the same");
        assert_eq!(budget, 0, "the envelope is now fully spent");

        // A third candidate must be refused without decoding: the budget is
        // spent, and under the old frame-bytes accounting it would have still
        // reported headroom here and admitted another full decode.
        let ((), decodes) = counting_decodes(async {
            let mut spent = budget;
            validate_within_budget("third.gif", "image/gif", &gif, &mut spent)
                .await
                .expect_err("a candidate arriving after the envelope is spent must be refused");
        })
        .await;
        assert_eq!(
            decodes, 0,
            "the refused candidate must not decode; the envelope is enforced before decode"
        );
    }

    #[tokio::test]
    async fn partial_frame_gif_charges_recurring_sub_rectangle() {
        // Partial-frame GIF regression: the decoder's temporary sub-rectangle
        // buffer is allocated and freed on every `next()`, so it accumulates.
        //
        // `GIF_ANIMATION_SCRATCH_MODEL.per_frame` includes this 4 B/px term.
        // A multi-frame partial GIF should charge N*(output+per_frame)+persistent,
        // and a later candidate must be refused when that cumulative work exhausts
        // the envelope.

        // Build a 2-frame 2×2 partial GIF: each frame is a 1×1 sub-rectangle at
        // different positions, forcing the partial-frame branch on every iteration.
        let mut partial = Vec::new();
        partial.extend_from_slice(b"GIF89a");
        partial.extend_from_slice(&[2u8, 0, 2, 0]); // logical screen 2×2
        partial.extend_from_slice(&[0xF0, 0, 0]); // global color table flags, bg, aspect
        // Global color table: 2 colors
        partial.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        partial.push(0x21); // graphics control extension
        partial.extend_from_slice(&[0xF9, 4, 0, 0, 0, 0, 0]);
        partial.push(0x2C); // image descriptor
        partial.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0, 0]); // sub-rect at (0,0) 1×1
        partial.push(2); // LZW min code size
        partial.extend_from_slice(&[2, 0x8C, 0x2D, 0]); // minimal LZW data + block terminator

        partial.push(0x21); // second frame
        partial.extend_from_slice(&[0xF9, 4, 0, 0, 0, 0, 0]);
        partial.push(0x2C);
        partial.extend_from_slice(&[1, 0, 1, 0, 1, 0, 1, 0, 0]); // sub-rect at (1,1) 1×1
        partial.push(2);
        partial.extend_from_slice(&[2, 0x8C, 0x2D, 0]);

        partial.push(0x3B); // trailer

        // Canvas is 2×2 = 4 px. Two frames at 4 B/px output each = 8 B total.
        // Per-frame transient = 4 B/px * 4 px = 16 B per frame.
        // Persistent = 4 B/px * 4 px = 16 B once.
        // Cumulative = 2*(4*4 + 16) + 16 = 2*32 + 16 = 80 B.
        let cumulative = 2 * (4 * 4 + GIF_ANIMATION_SCRATCH_MODEL.per_frame * 4)
            + GIF_ANIMATION_SCRATCH_MODEL.persistent * 4;

        let mut budget = cumulative;
        let charged = validate_within_budget("partial.gif", "image/gif", &partial, &mut budget)
            .await
            .expect("the partial GIF fits a budget sized for its cumulative transient work");
        assert_eq!(
            charged, cumulative,
            "the partial GIF is charged every frame's sub-rectangle plus persistent canvas"
        );
        assert_eq!(budget, 0, "the cumulative work consumes the envelope");

        let ((), decodes) = counting_decodes(async {
            let mut spent = budget;
            validate_within_budget("next.gif", "image/gif", &partial, &mut spent)
                .await
                .expect_err("the next candidate is refused against the spent envelope");
        })
        .await;
        assert_eq!(
            decodes, 0,
            "the refused candidate does not decode: recurring transient work closed the budget"
        );
    }

    #[tokio::test]
    async fn non_rgba_apng_charges_recurring_conversion() {
        // RGB8 APNG regression: the decoder reads a raw Rgb8 frame buffer and
        // allocates a separate Rgba8 source before blending. Both are live
        // simultaneously, and both recur on every frame, so they accumulate.

        // Anchor the expectation to the decoder's *actual* allocations rather
        // than to `APNG_SCRATCH_MODEL.per_frame`. Deriving the expected charge
        // from the constant makes the test pass at whatever value the constant
        // happens to hold, which is exactly how an undercount survives review.
        //
        // From `image` 0.25.10 `src/codecs/png.rs`:
        //   - `:418-425` allocates the raw frame buffer, 3 B/px for `Rgb8`;
        //   - `:456-470` allocates the converted RGBA `source`, 4 B/px;
        //   - `:477-479` frees the raw buffer only *after* that conversion.
        // So the recurring cost is 3 + 4 = 7 B/px, and the two persistent
        // canvases (`current`, `previous`) are 4 + 4 = 8 B/px.
        const APNG_RGB8_RAW_BYTES_PER_PIXEL: u64 = 3;
        const APNG_CONVERTED_SOURCE_BYTES_PER_PIXEL: u64 = 4;
        const APNG_PERSISTENT_CANVASES_BYTES_PER_PIXEL: u64 = 8;
        const APNG_REAL_PER_FRAME_BYTES_PER_PIXEL: u64 =
            APNG_RGB8_RAW_BYTES_PER_PIXEL + APNG_CONVERTED_SOURCE_BYTES_PER_PIXEL;

        // Compile-time facts about the pinned decoder, so lowering either term
        // below what the decoder really allocates fails the build rather than
        // waiting for this test to run.
        const _: () = assert!(
            APNG_SCRATCH_MODEL.per_frame >= APNG_REAL_PER_FRAME_BYTES_PER_PIXEL,
            "the APNG recurring term must cover the decoder's simultaneously live raw and \
             converted RGBA buffers (3 + 4 = 7 B/px for Rgb8)"
        );
        const _: () = assert!(
            APNG_SCRATCH_MODEL.persistent >= APNG_PERSISTENT_CANVASES_BYTES_PER_PIXEL,
            "the APNG persistent term must cover both retained canvases (4 + 4 = 8 B/px)"
        );

        let rgb_apng = two_frame_apng_with_color(false); // Rgb8, not Rgba8

        // Two 1×1 Rgb8 frames: 4 B output each (the decoder yields RGBA8),
        // plus the recurring raw+source pair, plus the canvases once.
        let cumulative = 2 * (4 + APNG_SCRATCH_MODEL.per_frame) + APNG_SCRATCH_MODEL.persistent;

        let mut budget = cumulative;
        let charged = validate_within_budget("rgb.png", "image/png", &rgb_apng, &mut budget)
            .await
            .expect("the RGB8 APNG fits a budget sized for its recurring conversion work");
        assert_eq!(
            charged, cumulative,
            "the RGB8 APNG is charged every frame's raw+source buffers plus persistent canvases"
        );
        assert_eq!(
            budget, 0,
            "the cumulative conversion work consumes the envelope"
        );

        let ((), decodes) = counting_decodes(async {
            let mut spent = budget;
            validate_within_budget("next.png", "image/png", &rgb_apng, &mut spent)
                .await
                .expect_err("the next candidate is refused against the spent envelope");
        })
        .await;
        assert_eq!(
            decodes, 0,
            "the refused candidate does not decode: recurring per-frame conversion closed the budget"
        );
    }

    fn two_frame_apng() -> Vec<u8> {
        two_frame_apng_with_color(true)
    }

    /// A two-frame APNG with a configurable color type.
    ///
    /// When `rgba` is `true` the frames use `ColorType::Rgba8` (the default).
    /// When `rgba` is `false` the frames use `ColorType::Rgb8`, which exercises
    /// the color-conversion path in `ApngDecoder::mix_next_frame`: the decoder
    /// reads a raw `Rgb8` frame buffer and allocates a separate `Rgba8` source
    /// before blending it into `current`. Both the raw and source buffers are
    /// live simultaneously, so the `Rgb8` path peaks at more bytes per pixel
    /// than the `Rgba8` path where `from_raw` reuses the same buffer.
    fn two_frame_apng_with_color(rgba: bool) -> Vec<u8> {
        fn crc32(name: &[u8; 4], data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for byte in name.iter().chain(data) {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 0 {
                        crc >> 1
                    } else {
                        0xEDB8_8320 ^ (crc >> 1)
                    };
                }
            }
            !crc
        }

        fn append_chunk(output: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
            output.extend_from_slice(&(data.len() as u32).to_be_bytes());
            output.extend_from_slice(name);
            output.extend_from_slice(data);
            output.extend_from_slice(&crc32(name, data).to_be_bytes());
        }

        // Reuse the encoder-backed still fixture's compressed scanline as each
        // APNG frame. This keeps the test dependency-free while constructing a
        // standards-shaped two-frame stream with explicit animation chunks.
        let still = if rgba {
            valid_png()
        } else {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                1,
                1,
                image::Rgb([255, 0, 0]),
            ))
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("test PNG encodes");
            buf.into_inner()
        };
        let mut idat = Vec::new();
        let mut offset = 8usize;
        while offset + 12 <= still.len() {
            let length = u32::from_be_bytes(
                still[offset..offset + 4]
                    .try_into()
                    .expect("chunk length is four bytes"),
            ) as usize;
            let chunk_end = offset + 12 + length;
            assert!(chunk_end <= still.len(), "test PNG chunks are in bounds");
            if &still[offset + 4..offset + 8] == b"IDAT" {
                idat.extend_from_slice(&still[offset + 8..offset + 8 + length]);
            }
            offset = chunk_end;
        }
        assert!(!idat.is_empty(), "test PNG contains compressed image data");

        let ihdr = [
            0,
            0,
            0,
            1, // width
            0,
            0,
            0,
            1, // height
            8,
            if rgba { 6 } else { 2 }, // bit depth, color type (RGBA8 / RGB8)
            0,
            0,
            0, // compression, filter, interlace
        ];
        let mut frame_control = [0u8; 26];
        frame_control[4..8].copy_from_slice(&1u32.to_be_bytes());
        frame_control[8..12].copy_from_slice(&1u32.to_be_bytes());
        frame_control[20..22].copy_from_slice(&1u16.to_be_bytes());
        frame_control[22..24].copy_from_slice(&100u16.to_be_bytes());

        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        append_chunk(&mut bytes, b"IHDR", &ihdr);
        let mut animation_control = Vec::with_capacity(8);
        animation_control.extend_from_slice(&2u32.to_be_bytes());
        animation_control.extend_from_slice(&0u32.to_be_bytes());
        append_chunk(&mut bytes, b"acTL", &animation_control);
        append_chunk(&mut bytes, b"fcTL", &frame_control);
        append_chunk(&mut bytes, b"IDAT", &idat);

        frame_control[..4].copy_from_slice(&1u32.to_be_bytes());
        append_chunk(&mut bytes, b"fcTL", &frame_control);
        let mut frame_data = Vec::with_capacity(4 + idat.len());
        frame_data.extend_from_slice(&2u32.to_be_bytes());
        frame_data.extend_from_slice(&idat);
        append_chunk(&mut bytes, b"fdAT", &frame_data);
        append_chunk(&mut bytes, b"IEND", &[]);
        bytes
    }

    fn corrupt_png_chunk_data(bytes: &mut [u8], wanted: &[u8; 4]) {
        let mut offset = 8usize;
        while offset + 12 <= bytes.len() {
            let length = u32::from_be_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("chunk length is four bytes"),
            ) as usize;
            let chunk_end = offset + 12 + length;
            assert!(chunk_end <= bytes.len(), "test PNG chunks are in bounds");
            if &bytes[offset + 4..offset + 8] == wanted {
                let data_offset = offset + 8 + usize::from(wanted == b"fdAT") * 4;
                assert!(data_offset < offset + 8 + length, "chunk has payload data");
                bytes[data_offset] ^= 0xFF;
                return;
            }
            offset = chunk_end;
        }
        panic!("test PNG contains the requested chunk");
    }

    #[tokio::test]
    async fn apng_validates_every_frame() {
        let valid = two_frame_apng();
        let allocation = validate_image_content(
            "anim.png",
            "image/png",
            &valid,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .expect("a valid two-frame APNG is accepted");
        // The charge is cumulative frame work plus the state the decoder holds
        // across the animation: two 1x1 frames give `total = 2 * 4` and one
        // canvas of APNG scratch.
        assert_eq!(
            allocation,
            2 * (4 + APNG_SCRATCH_MODEL.per_frame) + APNG_SCRATCH_MODEL.persistent,
            "an accepted APNG charges every frame's output+transient plus its persistent canvases"
        );

        let mut corrupt = valid;
        corrupt_png_chunk_data(&mut corrupt, b"fdAT");
        validate_image_content(
            "anim.png",
            "image/png",
            &corrupt,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .expect_err("a corrupt later APNG frame must be rejected");
    }

    #[tokio::test]
    async fn non_rgba_apng_conversion_buffers_are_accounted() {
        // `ApngDecoder::mix_next_frame` keeps `current` and `previous` RGBA
        // canvases live, then for a non-RGBA color type it reads a raw frame
        // buffer *and* allocates a separate RGBA `source` to convert into
        // before blending (`image-0.25.10/src/codecs/png.rs:456-479`). Both are
        // live at once, so an Rgb8 APNG peaks at
        // `current(4) + previous(4) + raw(3) + source(4) = 15 B/px` while its
        // `total_bytes()` output is only 3 B/px.
        //
        // Charging 8 B/px of scratch covered only the two persistent canvases
        // and under-accounted every non-RGBA APNG. The bound must cover the
        // worst accepted color type, which is Rgb8.
        let rgb8 = two_frame_apng_with_color(false);

        let charged = validate_image_content("rgb8.png", "image/png", &rgb8, u64::MAX)
            .await
            .expect("a valid Rgb8 APNG is accepted");

        // The real Rgb8 peak, from the source-confirmed allocation list above.
        let real_peak = 4 + 4 + 3 + 4;
        assert!(
            charged >= real_peak,
            "an Rgb8 APNG must be charged at least its decoder peak ({real_peak} B for 1x1); \
             got {charged}"
        );

        // The RGBA8 shape must keep working; it simply has no conversion pair.
        let rgba8 = two_frame_apng_with_color(true);
        validate_image_content("rgba8.png", "image/png", &rgba8, u64::MAX)
            .await
            .expect("a valid Rgba8 APNG is still accepted");
    }

    #[tokio::test]
    async fn apng_with_background_disposal_is_refused_before_decode() {
        // `ApngDecoder::mix_next_frame` handles `DisposeOp::Background` by
        // collecting the full disposal region into a
        // `Vec<(u32, u32, Rgba<u8>)>` — 12 bytes per pixel — before clearing
        // it (`image-0.25.10/src/codecs/png.rs:385-401`). That allocation is
        // not preceded by any `Limits::reserve*`, so it is invisible to both
        // the per-image decoder limit and the aggregate accounting. A
        // full-canvas 2000×2000 APNG with dispose_op=Background can therefore
        // allocate ~48 MiB more than its header projection implies, even when
        // the frame and canvas dimensions stay below the per-image cap.
        //
        // The fix is to refuse any APNG that uses background disposal before
        // the decoder runs, detected from the raw `fcTL` bytes.
        //
        // Build a 1×1 APNG whose first fcTL chunk sets dispose_op=Background.
        // The `two_frame_apng_with_color` helper stores the frame_control
        // array directly into the chunk body and the dispose_op sits at byte 24
        // of that 26-byte payload (offset 24 from the payload start, which is
        // right after the 4-byte length + 4-byte "fcTL" type in the stream).
        // Reproduce the minimal fixture here with the disposal byte set.
        let apng_with_background_disposal = {
            fn crc32(name: &[u8; 4], data: &[u8]) -> u32 {
                let mut crc = 0xFFFF_FFFFu32;
                for byte in name.iter().chain(data) {
                    crc ^= u32::from(*byte);
                    for _ in 0..8 {
                        crc = if crc & 1 == 0 {
                            crc >> 1
                        } else {
                            0xEDB8_8320 ^ (crc >> 1)
                        };
                    }
                }
                !crc
            }
            fn append_chunk(output: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
                output.extend_from_slice(&(data.len() as u32).to_be_bytes());
                output.extend_from_slice(name);
                output.extend_from_slice(data);
                output.extend_from_slice(&crc32(name, data).to_be_bytes());
            }

            let still = valid_png();
            let mut idat = Vec::new();
            let mut offset = 8usize;
            while offset + 12 <= still.len() {
                let length =
                    u32::from_be_bytes(still[offset..offset + 4].try_into().unwrap()) as usize;
                let chunk_end = offset + 12 + length;
                if &still[offset + 4..offset + 8] == b"IDAT" {
                    idat.extend_from_slice(&still[offset + 8..offset + 8 + length]);
                }
                offset = chunk_end;
            }

            let ihdr = [0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0];
            let mut frame_control = [0u8; 26];
            frame_control[4..8].copy_from_slice(&1u32.to_be_bytes()); // width
            frame_control[8..12].copy_from_slice(&1u32.to_be_bytes()); // height
            frame_control[20..22].copy_from_slice(&1u16.to_be_bytes()); // delay_num
            frame_control[22..24].copy_from_slice(&100u16.to_be_bytes()); // delay_den
            frame_control[24] = 1; // DisposeOp::Background

            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            append_chunk(&mut bytes, b"IHDR", &ihdr);
            let mut actl = Vec::new();
            actl.extend_from_slice(&2u32.to_be_bytes()); // num_frames
            actl.extend_from_slice(&0u32.to_be_bytes()); // num_plays
            append_chunk(&mut bytes, b"acTL", &actl);
            append_chunk(&mut bytes, b"fcTL", &frame_control); // dispose_op=Background
            append_chunk(&mut bytes, b"IDAT", &idat);
            frame_control[..4].copy_from_slice(&1u32.to_be_bytes()); // next seq
            frame_control[24] = 0; // second frame uses None so it would decode fine
            append_chunk(&mut bytes, b"fcTL", &frame_control);
            let mut fdat = Vec::with_capacity(4 + idat.len());
            fdat.extend_from_slice(&2u32.to_be_bytes());
            fdat.extend_from_slice(&idat);
            append_chunk(&mut bytes, b"fdAT", &fdat);
            append_chunk(&mut bytes, b"IEND", &[]);
            bytes
        };

        // A 1×1 APNG is nowhere near the per-image ceiling, so the only reason
        // it is refused is the background-disposal check — not a size or decode
        // error. Without the check this fixture decodes successfully.
        let error = validate_image_content(
            "bg.png",
            "image/png",
            &apng_with_background_disposal,
            u64::MAX,
        )
        .await
        .expect_err("an APNG with background disposal must be refused before decode");

        // The refusal drives the projection above the per-image ceiling
        // (`projected_allocation` returns `MAX_DECODED_IMAGE_ALLOC_BYTES + 1`),
        // so `per_image_cap_refusal` fires before the decoder is ever entered.
        let reason = error.to_string();
        assert!(
            reason.contains("exceeds per-image limit"),
            "the refusal must come from the pre-decode ceiling check; got: {reason}"
        );

        // An APNG without background disposal must still be accepted.
        let apng_none_disposal = two_frame_apng_with_color(true);
        validate_image_content("ok.png", "image/png", &apng_none_disposal, u64::MAX)
            .await
            .expect("an APNG without background disposal must still be accepted");
    }

    fn lossless_webp(pixel: [u8; 3]) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::ImageEncoder::write_image(
            image::codecs::webp::WebPEncoder::new_lossless(&mut bytes),
            &pixel,
            1,
            1,
            image::ExtendedColorType::Rgb8,
        )
        .expect("test WebP frame encodes");
        bytes
    }

    fn append_webp_chunk(output: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
        output.extend_from_slice(name);
        output.extend_from_slice(&(data.len() as u32).to_le_bytes());
        output.extend_from_slice(data);
        if !data.len().is_multiple_of(2) {
            output.push(0);
        }
    }

    fn two_frame_webp() -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        // Animation flag, three reserved bytes, then 24-bit canvas width-1
        // and height-1. Both dimensions are one pixel.
        append_webp_chunk(&mut body, b"VP8X", &[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        append_webp_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);

        for encoded in [lossless_webp([255, 0, 0]), lossless_webp([0, 255, 0])] {
            let mut frame = vec![0; 16];
            frame[12] = 1; // one-millisecond duration
            frame.extend_from_slice(&encoded[12..]);
            append_webp_chunk(&mut body, b"ANMF", &frame);
        }

        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    fn corrupt_second_webp_frame(bytes: &mut [u8]) {
        let mut offset = 12usize;
        let mut animation_frames = 0usize;
        while offset + 8 <= bytes.len() {
            let length = u32::from_le_bytes(
                bytes[offset + 4..offset + 8]
                    .try_into()
                    .expect("chunk length is four bytes"),
            ) as usize;
            let padded_length = length + (length % 2);
            if &bytes[offset..offset + 4] == b"ANMF" {
                animation_frames += 1;
                if animation_frames == 2 {
                    let frame_bitstream = offset + 8 + 16 + 8;
                    assert!(frame_bitstream < bytes.len());
                    bytes[frame_bitstream] ^= 0xFF;
                    return;
                }
            }
            offset += 8 + padded_length;
        }
        panic!("test WebP contains a second animation frame");
    }

    #[tokio::test]
    async fn animated_webp_validates_every_frame() {
        let valid = two_frame_webp();
        let allocation = validate_image_content(
            "anim.webp",
            "image/webp",
            &valid,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .expect("a valid two-frame animated WebP is accepted");
        // The charge is cumulative frame work plus the state the decoder holds
        // across the animation: two 1x1 frames give `total = 2 * 4` and one
        // canvas of animated-WebP scratch.
        assert_eq!(
            allocation,
            2 * (4 + WEBP_ANIMATED_SCRATCH_MODEL.per_frame)
                + WEBP_ANIMATED_SCRATCH_MODEL.persistent,
            "an accepted animated WebP charges every frame's output+transient plus its persistent canvas"
        );

        let mut corrupt = valid;
        corrupt_second_webp_frame(&mut corrupt);
        validate_image_content(
            "anim.webp",
            "image/webp",
            &corrupt,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
        )
        .await
        .expect_err("a corrupt later WebP frame must be rejected");
    }

    /// A WebP whose `VP8X` canvas is exactly `dimension` x `dimension`.
    ///
    /// `animated` selects the `ANIM`/`ANMF` form; the frames themselves stay
    /// 1x1 so the fixture is small, proving the declared canvas alone is what
    /// gets the payload refused.
    fn webp_with_canvas(dimension: u32, animated: bool) -> Vec<u8> {
        // 24-bit little-endian canvas width-1 and height-1.
        let minus_one = dimension - 1;
        let encoded = minus_one.to_le_bytes();
        let canvas_minus_one = [encoded[0], encoded[1], encoded[2]];

        let mut vp8x = vec![if animated { 0x02 } else { 0x00 }, 0, 0, 0];
        vp8x.extend_from_slice(&canvas_minus_one);
        vp8x.extend_from_slice(&canvas_minus_one);

        let mut body = b"WEBP".to_vec();
        append_webp_chunk(&mut body, b"VP8X", &vp8x);

        if animated {
            append_webp_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);
            for encoded in [lossless_webp([255, 0, 0]), lossless_webp([0, 255, 0])] {
                let mut frame = vec![0; 16];
                frame[12] = 1; // one-millisecond duration
                frame.extend_from_slice(&encoded[12..]);
                append_webp_chunk(&mut body, b"ANMF", &frame);
            }
        } else {
            let encoded = lossless_webp([255, 0, 0]);
            append_webp_chunk(&mut body, b"VP8L", &encoded[20..]);
        }

        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    /// A WebP whose `VP8X` canvas is 5000x5000 — strictly above the projection
    /// threshold.
    fn oversized_canvas_webp(animated: bool) -> Vec<u8> {
        webp_with_canvas(5000, animated)
    }

    #[tokio::test]
    async fn webp_canvas_at_the_per_image_cap_is_refused_before_allocation() {
        // Before the peak-aware bound, `projected_allocation` returned w*h*4 for
        // every image. For a 4096x4096 WebP, w*h*4 = MAX_DECODED_IMAGE_ALLOC_BYTES
        // exactly, so a `>` comparison would have admitted it. Now the bound
        // includes the decoder's scratch cost too, so even a still 4096x4096 WebP
        // projects well above the cap and is refused on the `>=` branch.
        const CAP_DIMENSION: u32 = 4096;
        // Sanity: the old w*h*4 value sat exactly on the boundary.
        assert_eq!(
            u64::from(CAP_DIMENSION) * u64::from(CAP_DIMENSION) * 4,
            MAX_DECODED_IMAGE_ALLOC_BYTES,
            "CAP_DIMENSION must be chosen so old w*h*4 sits exactly on the cap"
        );
        // Sanity: the peak-aware projection for a still WebP at this size is
        // output(3 B/px) + still scratch, strictly above the cap.
        let still_peak = u64::from(CAP_DIMENSION)
            * u64::from(CAP_DIMENSION)
            * (3 + WEBP_STILL_SCRATCH_BYTES_PER_PIXEL);
        assert!(
            still_peak > MAX_DECODED_IMAGE_ALLOC_BYTES,
            "the still-WebP peak at CAP_DIMENSION must exceed the cap: {still_peak} vs {MAX_DECODED_IMAGE_ALLOC_BYTES}"
        );

        // An unbounded aggregate allowance so the per-image cap is the only
        // gate under test. At this canvas the animated peak model also exceeds
        // the 256 MiB aggregate envelope, and an aggregate refusal would prove
        // nothing about the per-image guard this test exists to cover.
        for animated in [false, true] {
            let webp = webp_with_canvas(CAP_DIMENSION, animated);

            let error = validate_image_content("boundary.webp", "image/webp", &webp, u64::MAX)
                .await
                .expect_err("a canvas landing exactly on the per-image cap must be refused");

            assert_eq!(
                multimodal_error_kind(&error),
                "corrupt_image",
                "animated={animated}"
            );
            assert!(
                error.to_string().contains("per-image limit"),
                "the refusal must name the per-image cap (animated={animated}): {error}"
            );
        }
    }

    #[tokio::test]
    async fn webp_below_cap_threshold_is_refused_when_decoder_peak_would_exceed_it() {
        // A 4000x4000 lossless non-alpha WebP projects to 64_000_000 bytes,
        // which is below MAX_DECODED_IMAGE_ALLOC_BYTES (67_108_864).  The old
        // width*height*4 projection would therefore admit it.  But
        // image-webp 0.2.4 allocates a width*height*4 RGBA scratch buffer AND
        // a separate width*height*3 RGB output before returning, so the actual
        // peak is ~112 MB — well above the 64 MiB cap.  projected_allocation
        // now adds the scratch cost, so the image is refused before any
        // decoder runs.
        // An unbounded budget so the per-image cap is the only gate being tested.
        // At 4000px the animated peak model exceeds the 256 MiB aggregate, and
        // an aggregate refusal would prove nothing about the per-image guard.
        for animated in [false, true] {
            let webp = webp_with_canvas(4000, animated);

            let error = validate_image_content("compact.webp", "image/webp", &webp, u64::MAX)
                .await
                .expect_err(
                    "a 4000x4000 WebP must be refused even though its projection is below the cap",
                );

            assert_eq!(
                multimodal_error_kind(&error),
                "corrupt_image",
                "animated={animated}"
            );
            assert!(
                error.to_string().contains("per-image limit"),
                "refusal must name the per-image cap (animated={animated}): {error}"
            );
        }
    }

    #[tokio::test]
    async fn ensure_decode_within_per_image_cap_flips_where_the_validator_does() {
        // A still WebP projects to output + scratch per pixel: 3 + 5 without
        // alpha (cap crossed between 2896 and 2897 px per side), 4 + 5 for a
        // lossless still with the VP8X alpha flag (between 2730 and 2731) and
        // 4 + 8 for a lossy one (between 2364 and 2365). The lossy fixtures
        // also carry a 10-byte `VP8 ` chunk, charged 5 B per byte, which moves
        // none of these boundaries. The sanity asserts tie those sides to the
        // constants, so a change to either fails here rather than silently
        // moving the boundary under the cases below.
        #[derive(Clone, Copy, Debug)]
        enum Kind {
            LosslessPlain,
            LossyPlain,
            LosslessAlpha,
            LossyAlpha,
        }
        let projected = |side: u32, per_pixel: u64| {
            u64::from(side) * u64::from(side) * per_pixel + 10 * WEBP_VP8_INPUT_BYTES_MULTIPLIER
        };
        let plain = 3 + WEBP_STILL_SCRATCH_BYTES_PER_PIXEL;
        let lossless_alpha = 4 + WEBP_STILL_SCRATCH_BYTES_PER_PIXEL;
        let lossy_alpha = 4 + WEBP_STILL_ALPHA_SCRATCH_BYTES_PER_PIXEL;
        assert!(projected(2896, plain) < MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(projected(2897, plain) >= MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(projected(2730, lossless_alpha) < MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(projected(2731, lossless_alpha) >= MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(projected(2364, lossy_alpha) < MAX_DECODED_IMAGE_ALLOC_BYTES);
        assert!(projected(2365, lossy_alpha) >= MAX_DECODED_IMAGE_ALLOC_BYTES);

        let cases = [
            (1000, Kind::LosslessPlain, false),
            (2896, Kind::LosslessPlain, false),
            (2897, Kind::LosslessPlain, true),
            (4000, Kind::LosslessPlain, true),
            (2896, Kind::LossyPlain, false),
            (2897, Kind::LossyPlain, true),
            (2730, Kind::LosslessAlpha, false),
            (2731, Kind::LosslessAlpha, true),
            (2364, Kind::LossyAlpha, false),
            (2365, Kind::LossyAlpha, true),
            (2730, Kind::LossyAlpha, true),
        ];
        for (side, kind, over_cap) in cases {
            let alpha = matches!(kind, Kind::LosslessAlpha | Kind::LossyAlpha);
            let mut webp = match kind {
                Kind::LosslessPlain | Kind::LosslessAlpha => webp_with_canvas(side, false),
                Kind::LossyPlain | Kind::LossyAlpha => {
                    still_lossy_webp((side, side), (side as u16, side as u16))
                }
            };
            if alpha {
                // The VP8X flags byte follows the 12-byte RIFF header and the
                // 8-byte chunk header; bit 4 is the alpha flag.
                webp[20] |= 0x10;
            }

            let gate = ensure_decode_within_per_image_cap("canvas.webp", "image/webp", &webp);
            let validator =
                validate_image_content("canvas.webp", "image/webp", &webp, u64::MAX).await;
            let validator_refused_on_cap = validator
                .as_ref()
                .err()
                .is_some_and(|error| error.to_string().contains("per-image limit"));

            assert_eq!(
                gate.is_err(),
                over_cap,
                "gate at {side}px alpha={alpha}: {gate:?}"
            );
            assert_eq!(
                validator_refused_on_cap, over_cap,
                "validator at {side}px alpha={alpha}: {validator:?}"
            );
            if over_cap {
                let error = gate.expect_err("checked above");
                assert!(
                    error.to_string().contains("per-image limit"),
                    "refusal must name the per-image cap: {error}"
                );
            }
        }
    }

    #[test]
    fn ensure_decode_within_per_image_cap_refuses_unreadable_input() {
        let readable = webp_with_canvas(1000, false);
        ensure_decode_within_per_image_cap("junk.webp", "image/webp", b"RIFF\0\0\0\0WEBPjunk")
            .expect_err("an unreadable header is refused, not admitted");
        ensure_decode_within_per_image_cap("x.bin", "application/pdf", &readable)
            .expect_err("an unsupported MIME is refused");
    }

    /// A `VP8` chunk payload carrying only the frame header the decoder reads
    /// before it allocates: the 3-byte tag (bit 0 clear = key frame), the
    /// start code `9d 01 2a`, then 14-bit width and height as little-endian
    /// u16s. Layout taken from `image-webp` 0.2.4 `vp8.rs` `read_frame_header`
    /// (which reads exactly these bytes and sizes `ybuf`/`ubuf`/`vbuf` from
    /// them) and `decoder.rs` `read_data` (the same offsets for the still path).
    fn vp8_header_payload(width: u16, height: u16) -> Vec<u8> {
        let mut payload = vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a];
        payload.extend_from_slice(&width.to_le_bytes());
        payload.extend_from_slice(&height.to_le_bytes());
        payload
    }

    fn riff_webp(body: Vec<u8>) -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(&body);
        bytes
    }

    fn vp8x_payload(animated: bool, canvas: (u32, u32)) -> Vec<u8> {
        let mut payload = vec![if animated { 0x02 } else { 0x00 }, 0, 0, 0];
        payload.extend_from_slice(&(canvas.0 - 1).to_le_bytes()[..3]);
        payload.extend_from_slice(&(canvas.1 - 1).to_le_bytes()[..3]);
        payload
    }

    /// A still lossy WebP: `VP8X` canvas around a `VP8` chunk whose own
    /// header declares `vp8`.
    fn still_lossy_webp(canvas: (u32, u32), vp8: (u16, u16)) -> Vec<u8> {
        let mut body = Vec::new();
        append_webp_chunk(&mut body, b"VP8X", &vp8x_payload(false, canvas));
        append_webp_chunk(&mut body, b"VP8 ", &vp8_header_payload(vp8.0, vp8.1));
        riff_webp(body)
    }

    /// An animated WebP with one `ANMF` frame of `rect` size holding a `VP8`
    /// chunk whose own header declares `vp8`; `with_alpha` puts an `ALPH`
    /// chunk before it, the order the decoder's lossy-with-alpha frame uses.
    fn animated_lossy_webp(
        canvas: (u32, u32),
        rect: (u32, u32),
        vp8: (u16, u16),
        with_alpha: bool,
    ) -> Vec<u8> {
        let name = if with_alpha { Some(b"VP8 ") } else { None };
        animated_webp_with_frame_chunk(canvas, rect, vp8, name)
    }

    /// As [`animated_lossy_webp`], but with `alpha_then` = `Some(name)` the
    /// frame is an `ALPH` chunk followed by a chunk called `name` that holds
    /// the VP8 header. `read_frame` decodes whatever follows an `ALPH` as VP8
    /// without looking at its name (`decoder.rs`, the `ALPH` arm).
    fn animated_webp_with_frame_chunk(
        canvas: (u32, u32),
        rect: (u32, u32),
        vp8: (u16, u16),
        alpha_then: Option<&[u8; 4]>,
    ) -> Vec<u8> {
        let with_alpha = alpha_then.is_some();
        let mut frame = vec![0u8; 16];
        frame[6..9].copy_from_slice(&(rect.0 - 1).to_le_bytes()[..3]);
        frame[9..12].copy_from_slice(&(rect.1 - 1).to_le_bytes()[..3]);
        if with_alpha {
            // Header byte 0 (uncompressed, unfiltered) plus one byte per
            // pixel: `read_alpha_chunk` reads exactly that, so the decoder
            // gets past the alpha and on to the VP8 chunk.
            let mut alpha = vec![0u8];
            alpha.resize(1 + (rect.0 * rect.1) as usize, 0);
            append_webp_chunk(&mut frame, b"ALPH", &alpha);
        }
        append_webp_chunk(
            &mut frame,
            alpha_then.unwrap_or(b"VP8 "),
            &vp8_header_payload(vp8.0, vp8.1),
        );

        let mut body = Vec::new();
        append_webp_chunk(&mut body, b"VP8X", &vp8x_payload(true, canvas));
        append_webp_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);
        append_webp_chunk(&mut body, b"ANMF", &frame);
        riff_webp(body)
    }

    #[tokio::test]
    async fn vp8_header_larger_than_the_enclosing_canvas_is_refused_before_decode() {
        // 16383x16383 is the largest size the 14-bit VP8 header can declare:
        // 1024 x 1024 macroblocks, 16384 * 16384 * 1.5 = 402_653_184 bytes of
        // frame planes, allocated by `read_frame_header` before the decoder
        // compares the header with the canvas. The canvas here is 16x16, so
        // the projection alone charges almost nothing.
        let fixtures = [
            ("still", still_lossy_webp((16, 16), (16383, 16383))),
            (
                "animated",
                animated_lossy_webp((16, 16), (16, 16), (16383, 16383), false),
            ),
            (
                "animated with ALPH",
                animated_lossy_webp((16, 16), (16, 16), (16383, 16383), true),
            ),
            // `read_frame` VP8-decodes whatever follows an `ALPH`, whatever its
            // name, and never compares that frame with the rectangle.
            (
                "animated, ALPH then a differently named chunk",
                animated_webp_with_frame_chunk((16, 16), (16, 16), (16383, 16383), Some(b"JUNK")),
            ),
            // Smaller than the canvas is a mismatch too: the decoder compares the
            // header with the canvas only after decoding the frame, and not at
            // all for the frame after an `ALPH`, so refusing it early costs
            // nothing.
            (
                "still, smaller header",
                still_lossy_webp((64, 64), (16, 16)),
            ),
        ];
        for (name, webp) in fixtures {
            let gate = ensure_decode_within_per_image_cap("vp8.webp", "image/webp", &webp)
                .expect_err(name);
            assert!(
                gate.to_string().contains("VP8 bitstream declares"),
                "{name}: the refusal must come from the dimension check: {gate}"
            );

            let validator = validate_image_content("vp8.webp", "image/webp", &webp, u64::MAX).await;
            let error = validator.expect_err(name);
            assert!(
                error.to_string().contains("VP8 bitstream declares"),
                "{name}: the validator must refuse it before decoding: {error}"
            );
        }
    }

    #[test]
    fn vp8_header_matching_the_enclosing_canvas_is_admitted_by_the_gate() {
        // Same shapes as the refused fixtures with consistent sizes: the new
        // check must not turn a well-formed lossy layout into a refusal.
        let fixtures = [
            ("still", still_lossy_webp((16, 16), (16, 16))),
            (
                "animated",
                animated_lossy_webp((16, 16), (16, 16), (16, 16), false),
            ),
            (
                "animated with ALPH",
                animated_lossy_webp((16, 16), (16, 16), (16, 16), true),
            ),
            (
                "animated, ALPH then a differently named chunk",
                animated_webp_with_frame_chunk((16, 16), (16, 16), (16, 16), Some(b"JUNK")),
            ),
            // A frame smaller than the canvas is legal: the rectangle, not the
            // canvas, is what the frame's VP8 header must equal.
            (
                "animated sub-rectangle",
                animated_lossy_webp((64, 64), (16, 16), (16, 16), false),
            ),
        ];
        for (name, webp) in fixtures {
            ensure_decode_within_per_image_cap("vp8.webp", "image/webp", &webp)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }

    /// The payload of a lossless 16x16 `VP8L` chunk, taken from what the
    /// `image` crate's own WebP encoder writes, so the decoder accepts it as a
    /// complete first frame.
    fn lossless_16x16_payload() -> Vec<u8> {
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::ImageBuffer::from_pixel(
            16,
            16,
            image::Rgb([200, 30, 30]),
        ))
        .write_to(&mut encoded, image::ImageFormat::WebP)
        .expect("test lossless WebP encodes");
        let encoded = encoded.into_inner();
        riff_chunks(&encoded[12..])
            .find(|(fourcc, _, _)| fourcc == b"VP8L")
            .map(|(_, payload, _)| payload.to_vec())
            .expect("the encoder writes a VP8L chunk")
    }

    /// A two-frame animation in which `read_frame` and the chunk scan disagree
    /// about where the second frame starts.
    ///
    /// Frame one is an `ANMF` of odd size holding a valid lossless 16x16 frame
    /// plus one trailing byte. `read_frame` finds frame two at
    /// `start + anmf_size + 8` (`decoder.rs`, `next_frame_start += anmf_size +
    /// 8`), the pad byte; the chunk scan steps over that byte. The pad byte is
    /// `A`, so the decoder reads `ANMF` there, with a size whose low byte is
    /// `0` and whose second byte is 0x21. The scan, one byte later, reads an
    /// unknown chunk `NMF0` of size 0x21 and steps over the whole hidden frame,
    /// so it never sees the `VP8 ` chunk declaring 64x64 inside it (a size the
    /// header could inflate to 16383x16383 at no cost to the file). A
    /// genuine `ANMF` after it keeps the frame count at two.
    fn animation_hiding_a_frame_behind_an_odd_anmf() -> Vec<u8> {
        let mut frame_one = vec![0u8; 16];
        frame_one[6..9].copy_from_slice(&[15, 0, 0]);
        frame_one[9..12].copy_from_slice(&[15, 0, 0]);
        append_webp_chunk(&mut frame_one, b"VP8L", &lossless_16x16_payload());
        frame_one.push(0);
        assert_eq!(frame_one.len() % 2, 1, "the first frame must be odd-sized");

        let mut body = Vec::new();
        append_webp_chunk(&mut body, b"VP8X", &vp8x_payload(true, (16, 16)));
        append_webp_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);
        body.extend_from_slice(b"ANMF");
        body.extend_from_slice(&(frame_one.len() as u32).to_le_bytes());
        body.extend_from_slice(&frame_one);
        // The pad byte the decoder reads as the start of frame two.
        body.push(b'A');
        body.extend_from_slice(b"NMF");
        body.extend_from_slice(&[0x30, 0x21, 0, 0]);
        // Frame two: a 16-byte frame header for a 16x16 rectangle, then a `VP8 `
        // chunk declaring 64x64, which differs from the 16x16 rectangle. A larger
        // size would make the decode in the test reserve the planes the gate
        // exists to avoid (384 MiB at 16383x16383). Its first byte also closes
        // the size the scan reads for `NMF0`, so it must be zero.
        body.extend_from_slice(&[0, 0, 0, 0, 0, 0, 15, 0, 0, 15, 0, 0, 0, 0, 0, 0]);
        append_webp_chunk(&mut body, b"VP8 ", &vp8_header_payload(64, 64));
        // The pad byte the scan steps over after `NMF0`.
        body.push(0);
        // A genuine `ANMF` so the scan counts two frames. The scan rejects an
        // `ANMF` under 24 bytes, so it carries an empty sub-chunk header.
        let mut genuine = vec![0u8; 16];
        genuine[6..9].copy_from_slice(&[15, 0, 0]);
        genuine[9..12].copy_from_slice(&[15, 0, 0]);
        append_webp_chunk(&mut genuine, b"VP8L", &[]);
        append_webp_chunk(&mut body, b"ANMF", &genuine);
        riff_webp(body)
    }

    #[test]
    fn odd_sized_anmf_chunk_is_refused_and_the_frame_it_hides_is_reachable() {
        let hostile = animation_hiding_a_frame_behind_an_odd_anmf();

        // What makes the refusal necessary: the decoder gets to frame two, which
        // the chunk scan files under an unknown chunk. Frame two has no pixel
        // data, so it ends in an error, but a bitstream error: the decoder read
        // the `VP8 ` header it was not meant to see, which is where it sizes
        // the planes.
        let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&hostile))
            .expect("the container parses");
        assert!(decoder.has_animation());
        let frames: Vec<_> = image::AnimationDecoder::into_frames(decoder).collect();
        assert_eq!(frames.len(), 2, "the scan counts two frames");
        frames[0]
            .as_ref()
            .expect("frame one is a valid lossless frame");
        let second = frames[1]
            .as_ref()
            .err()
            .expect("frame two has no pixel data");
        assert!(
            format!("{second:?}").contains("BitStreamError"),
            "frame two must fail inside its VP8 bitstream, not on a chunk header: {second:?}"
        );

        // The plain odd-sized shape, without the hiding trick.
        let mut plain = Vec::new();
        append_webp_chunk(&mut plain, b"VP8X", &vp8x_payload(true, (16, 16)));
        append_webp_chunk(&mut plain, b"ANIM", &[0, 0, 0, 0, 0, 0]);
        let mut frame = vec![0u8; 16];
        frame[6..9].copy_from_slice(&[15, 0, 0]);
        frame[9..12].copy_from_slice(&[15, 0, 0]);
        append_webp_chunk(&mut frame, b"VP8L", &lossless_16x16_payload());
        frame.push(0);
        plain.extend_from_slice(b"ANMF");
        plain.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        plain.extend_from_slice(&frame);
        plain.push(0);
        let plain = riff_webp(plain);

        for (name, webp) in [("hiding a frame", hostile), ("plain odd size", plain)] {
            let error = ensure_decode_within_per_image_cap("odd.webp", "image/webp", &webp)
                .expect_err(name);
            assert!(
                error.to_string().contains("ANMF chunk has an odd size"),
                "{name}: {error}"
            );
        }
    }

    /// A canvas-sized `VP8 ` chunk of `chunk_len` payload bytes: the VP8X canvas
    /// and the bitstream header agree on `side` x `side`, and the rest of the
    /// payload is zeros the gate never reads.
    fn lossy_still_with_chunk_of(side: u16, chunk_len: usize) -> Vec<u8> {
        let mut payload = vp8_header_payload(side, side);
        payload.resize(chunk_len, 0);
        let mut body = Vec::new();
        append_webp_chunk(
            &mut body,
            b"VP8X",
            &vp8x_payload(false, (side.into(), side.into())),
        );
        append_webp_chunk(&mut body, b"VP8 ", &payload);
        riff_webp(body)
    }

    #[test]
    fn the_size_of_a_vp8_chunk_is_charged_whatever_the_canvas() {
        // The decoder holds a `VP8 ` chunk several times over while it decodes
        // (see `WEBP_VP8_INPUT_BYTES_MULTIPLIER`), so the projection adds that
        // term to the per-pixel charge. A 2048x2048 still is charged 8 B/px,
        // 33,554,432 B; the term brings it to the cap at the smallest chunk
        // whose charge reaches it, and the two sizes either side must flip.
        let side = 2048u16;
        let per_pixel = 3 + WEBP_STILL_SCRATCH_BYTES_PER_PIXEL;
        let base = u64::from(side) * u64::from(side) * per_pixel;
        let boundary =
            (MAX_DECODED_IMAGE_ALLOC_BYTES - base).div_ceil(WEBP_VP8_INPUT_BYTES_MULTIPLIER);
        assert!(
            base + (boundary - 1) * WEBP_VP8_INPUT_BYTES_MULTIPLIER < MAX_DECODED_IMAGE_ALLOC_BYTES
        );
        assert!(base + boundary * WEBP_VP8_INPUT_BYTES_MULTIPLIER >= MAX_DECODED_IMAGE_ALLOC_BYTES);

        // The boundary above follows the constant, so it holds for any value.
        // This pins the value itself: 3.00 B held per chunk byte measured, plus
        // one for the validator's copy of the input, plus one of margin.
        let small = u64::from(64u16) * u64::from(64u16) * per_pixel;
        assert_eq!(
            projected_allocation(
                "pin.webp",
                "image/webp",
                &lossy_still_with_chunk_of(64, 1_000_000)
            )
            .expect("the header parses"),
            small + 5_000_000,
            "one million bytes of VP8 chunk are charged 5 B each"
        );

        let admitted = lossy_still_with_chunk_of(side, boundary as usize - 1);
        ensure_decode_within_per_image_cap("pad.webp", "image/webp", &admitted)
            .expect("one byte under the boundary is admitted");

        let refused = lossy_still_with_chunk_of(side, boundary as usize);
        let error = ensure_decode_within_per_image_cap("pad.webp", "image/webp", &refused)
            .expect_err("the boundary itself is refused");
        assert!(error.to_string().contains("per-image limit"), "{error}");

        // The same bitstream behind an `ALPH`, in an animation frame: the
        // sub-chunk after an `ALPH` is decoded as VP8 whatever it is called.
        let mut frame = vec![0u8; 16];
        frame[6..9].copy_from_slice(&(u32::from(side) - 1).to_le_bytes()[..3]);
        frame[9..12].copy_from_slice(&(u32::from(side) - 1).to_le_bytes()[..3]);
        append_webp_chunk(&mut frame, b"ALPH", &[0, 0]);
        let mut payload = vp8_header_payload(side, side);
        payload.resize(2_000_000, 0);
        append_webp_chunk(&mut frame, b"JUNK", &payload);
        let mut body = Vec::new();
        append_webp_chunk(
            &mut body,
            b"VP8X",
            &vp8x_payload(true, (side.into(), side.into())),
        );
        append_webp_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);
        append_webp_chunk(&mut body, b"ANMF", &frame);
        let animated = riff_webp(body);
        // 2048² animated is already over the cap on its own, so the check is
        // the charge itself, not the verdict. The VP8X alpha flag is unset, so
        // the output is `Rgb8`, 3 B/px.
        let charged =
            projected_allocation("anim.webp", "image/webp", &animated).expect("the header parses");
        let without_term =
            u64::from(side) * u64::from(side) * (3 + WEBP_ANIMATED_SCRATCH_BYTES_PER_PIXEL);
        assert_eq!(
            charged,
            without_term + 2_000_000 * WEBP_VP8_INPUT_BYTES_MULTIPLIER,
            "the chunk after an ALPH counts as a VP8 bitstream whatever its name"
        );
    }

    #[test]
    fn vp8_header_off_by_one_pixel_is_refused() {
        // The comparison is exact: one pixel either way is a mismatch, in the
        // still path and in the animated frame rectangle.
        let fixtures = [
            ("still, 17 wide", still_lossy_webp((16, 16), (17, 16))),
            ("still, 17 tall", still_lossy_webp((16, 16), (16, 17))),
            ("still, 15 wide", still_lossy_webp((16, 16), (15, 16))),
            (
                "animated, 17 tall",
                animated_lossy_webp((16, 16), (16, 16), (16, 17), false),
            ),
        ];
        for (name, webp) in fixtures {
            let error =
                ensure_decode_within_per_image_cap("px.webp", "image/webp", &webp).expect_err(name);
            assert!(
                error.to_string().contains("VP8 bitstream declares"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn vp8_scale_bits_do_not_count_towards_the_declared_size() {
        // The top two bits of each 16-bit dimension are an upscaling hint, not
        // part of the size (`image-webp` `vp8.rs`, `read_frame_header` masks
        // with 0x3FFF). A header `16 | 0x4000` by `16 | 0x8000` declares 16x16.
        let scaled = still_lossy_webp((16, 16), (16 | 0x4000, 16 | 0x8000));
        ensure_decode_within_per_image_cap("scale.webp", "image/webp", &scaled)
            .expect("scale bits must be masked off before the comparison");

        // And the mask is not a way to hide a large size: the low 14 bits are
        // still compared.
        let large = still_lossy_webp((16, 16), (16383 | 0x4000, 16383 | 0x8000));
        let error = ensure_decode_within_per_image_cap("scale.webp", "image/webp", &large)
            .expect_err("a 16383x16383 header is refused whatever its scale bits");
        assert!(
            error.to_string().contains("declares 16383x16383"),
            "{error}"
        );
    }

    // Real lossy WebPs, 2x2 pixels, encoded by libwebp through Pillow 10.4.0
    // (`quality=50, method=6`): a bare `VP8` still, a `VP8X` still with an
    // `ALPH` chunk, and a two-frame animation. Unlike the header-only fixtures
    // above, the decoder can decode these, so they pin that the canvas check
    // does not refuse files the decoder accepts.
    const LOSSY_STILL: &[u8] = include_bytes!("testdata/lossy_still_2x2.webp");
    const LOSSY_ALPHA: &[u8] = include_bytes!("testdata/lossy_alpha_2x2.webp");
    const LOSSY_ANIMATION: &[u8] = include_bytes!("testdata/lossy_anim_2x2.webp");

    #[tokio::test]
    async fn real_lossy_webps_pass_the_canvas_check_and_decode() {
        for (name, webp, frames) in [
            ("still", LOSSY_STILL, 1),
            ("still with alpha", LOSSY_ALPHA, 1),
            ("animation", LOSSY_ANIMATION, 2),
        ] {
            ensure_decode_within_per_image_cap("real.webp", "image/webp", webp)
                .unwrap_or_else(|error| panic!("{name}: the gate refused it: {error}"));
            if let Err(failure) =
                validate_image_content("real.webp", "image/webp", webp, u64::MAX).await
            {
                panic!("{name}: the validator refused it: {failure}");
            }
            if frames == 1 {
                let image = image::load_from_memory_with_format(webp, image::ImageFormat::WebP)
                    .unwrap_or_else(|error| panic!("{name}: does not decode: {error}"));
                assert_eq!((image.width(), image.height()), (2, 2), "{name}");
            } else {
                let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(webp))
                    .expect("the animation parses");
                let decoded: Vec<_> = image::AnimationDecoder::into_frames(decoder).collect();
                assert_eq!(decoded.len(), frames, "{name}");
                for frame in decoded {
                    frame.unwrap_or_else(|error| panic!("{name}: frame fails: {error}"));
                }
            }
        }
    }

    #[test]
    fn real_lossy_webp_with_an_enlarged_bitstream_header_is_refused() {
        // The same real files with only the VP8 header's width and height
        // rewritten to 16383. With a `VP8X` canvas of 2x2 around it the header
        // contradicts the canvas; a bare `VP8` file has no canvas, so its
        // header is the size and the per-image cap refuses it instead.
        for (name, webp, message) in [
            ("still", LOSSY_STILL, "exceeds per-image limit"),
            ("still with alpha", LOSSY_ALPHA, "declares 16383x16383"),
            ("animation", LOSSY_ANIMATION, "declares 16383x16383"),
        ] {
            let start_code = webp
                .windows(3)
                .position(|window| window == [0x9d, 0x01, 0x2a])
                .expect("the file holds a VP8 start code");
            let mut tampered = webp.to_vec();
            tampered[start_code + 3..start_code + 7].copy_from_slice(&[0xff, 0x3f, 0xff, 0x3f]);
            let error = ensure_decode_within_per_image_cap("real.webp", "image/webp", &tampered)
                .expect_err(name);
            assert!(error.to_string().contains(message), "{name}: {error}");
        }
    }

    /// The payload of one `ANMF` frame: a 16-byte frame header for a `rect`
    /// rectangle followed by a `VP8 ` chunk whose own header declares `vp8`.
    fn anmf_frame_payload(rect: (u32, u32), vp8: (u16, u16)) -> Vec<u8> {
        let mut frame = vec![0u8; 16];
        frame[6..9].copy_from_slice(&(rect.0 - 1).to_le_bytes()[..3]);
        frame[9..12].copy_from_slice(&(rect.1 - 1).to_le_bytes()[..3]);
        append_webp_chunk(&mut frame, b"VP8 ", &vp8_header_payload(vp8.0, vp8.1));
        frame
    }

    fn animated_webp_of_frames(canvas: (u32, u32), frames: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        append_webp_chunk(&mut body, b"VP8X", &vp8x_payload(true, canvas));
        append_webp_chunk(&mut body, b"ANIM", &[0, 0, 0, 0, 0, 0]);
        for frame in frames {
            append_webp_chunk(&mut body, b"ANMF", frame);
        }
        riff_webp(body)
    }

    #[test]
    fn every_frame_of_an_animation_is_checked_not_only_the_first() {
        let ok = || anmf_frame_payload((16, 16), (16, 16));
        let big = || anmf_frame_payload((16, 16), (16383, 16383));
        for (name, frames) in [
            ("second frame", vec![ok(), big()]),
            ("third frame", vec![ok(), ok(), big()]),
        ] {
            let webp = animated_webp_of_frames((16, 16), &frames);
            let error = ensure_decode_within_per_image_cap("anim.webp", "image/webp", &webp)
                .expect_err(name);
            assert!(
                error.to_string().contains("ANMF frame"),
                "{name}: the refusal must name the frame check: {error}"
            );
        }
        let all_matching = animated_webp_of_frames((16, 16), &[ok(), ok(), ok()]);
        ensure_decode_within_per_image_cap("anim.webp", "image/webp", &all_matching)
            .expect("three matching frames are admitted");
    }

    #[test]
    fn an_alph_with_nothing_after_it_is_admitted() {
        // `ALPH` is the last sub-chunk of the frame: there is no VP8 header
        // after it to check, and the walk must not read past the frame for one.
        let mut frame = vec![0u8; 16];
        frame[6..9].copy_from_slice(&[15, 0, 0]);
        frame[9..12].copy_from_slice(&[15, 0, 0]);
        append_webp_chunk(&mut frame, b"ALPH", &[0u8; 1 + 16 * 16]);
        let webp = animated_webp_of_frames((16, 16), &[frame]);
        ensure_decode_within_per_image_cap("alph.webp", "image/webp", &webp)
            .expect("an ALPH with no following chunk has nothing to check");
    }

    #[test]
    fn metadata_chunks_before_the_vp8_chunk_do_not_hide_it() {
        // `ICCP` of 4 bytes and `EXIF` of 5 (odd, so followed by a pad byte)
        // sit between `VP8X` and `VP8 `: the walk has to step over both, pad
        // included, to land on the `VP8 ` header.
        let still = |vp8: (u16, u16)| {
            let mut body = Vec::new();
            append_webp_chunk(&mut body, b"VP8X", &vp8x_payload(false, (16, 16)));
            append_webp_chunk(&mut body, b"ICCP", &[1, 2, 3, 4]);
            append_webp_chunk(&mut body, b"EXIF", &[1, 2, 3, 4, 5]);
            append_webp_chunk(&mut body, b"VP8 ", &vp8_header_payload(vp8.0, vp8.1));
            riff_webp(body)
        };
        ensure_decode_within_per_image_cap("meta.webp", "image/webp", &still((16, 16)))
            .expect("matching header behind metadata chunks is admitted");
        let error =
            ensure_decode_within_per_image_cap("meta.webp", "image/webp", &still((16383, 16383)))
                .expect_err("a large header behind metadata chunks is still found");
        assert!(
            error.to_string().contains("declares 16383x16383"),
            "{error}"
        );
    }

    #[test]
    fn a_repeated_vp8_chunk_is_checked_in_full() {
        // The decoder uses the first `VP8 ` chunk and ignores later ones; the
        // walk checks every one it meets, so it refuses a file whose second
        // `VP8 ` disagrees with the canvas even though the decoder would not
        // read it. That is deliberate: a superset is safe, a subset is not.
        let mut body = Vec::new();
        append_webp_chunk(&mut body, b"VP8X", &vp8x_payload(false, (16, 16)));
        append_webp_chunk(&mut body, b"VP8 ", &vp8_header_payload(16, 16));
        append_webp_chunk(&mut body, b"VP8 ", &vp8_header_payload(16383, 16383));
        let error =
            ensure_decode_within_per_image_cap("twice.webp", "image/webp", &riff_webp(body))
                .expect_err("the second VP8 chunk disagrees with the canvas");
        assert!(
            error.to_string().contains("declares 16383x16383"),
            "{error}"
        );
    }

    #[test]
    fn files_without_a_canvas_or_with_lossless_frames_are_left_to_the_other_checks() {
        // A bare `VP8` or `VP8L` has no enclosing canvas to contradict (its own
        // header is the size, which the projection charges), and a `VP8L`
        // inside an `ANMF` is compared by the decoder before it allocates
        // (`lossless.rs`), so the walk ignores it whatever it holds.
        let mut bare_vp8 = Vec::new();
        append_webp_chunk(&mut bare_vp8, b"VP8 ", &vp8_header_payload(16383, 16383));
        let mut bare_vp8l = Vec::new();
        append_webp_chunk(&mut bare_vp8l, b"VP8L", &[0xff; 10]);
        let mut lossless_frame = vec![0u8; 16];
        lossless_frame[6..9].copy_from_slice(&[15, 0, 0]);
        lossless_frame[9..12].copy_from_slice(&[15, 0, 0]);
        append_webp_chunk(&mut lossless_frame, b"VP8L", &[0xff; 10]);
        for (name, webp) in [
            ("bare VP8", riff_webp(bare_vp8)),
            ("bare VP8L", riff_webp(bare_vp8l)),
            (
                "VP8L inside ANMF",
                animated_webp_of_frames((16, 16), &[lossless_frame]),
            ),
        ] {
            ensure_vp8_matches_enclosing_canvas("x.webp", "image/webp", &webp)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }

    #[test]
    fn vp8_dimension_check_refuses_structures_it_cannot_read() {
        // Calls the helper directly: `projected_allocation` would stop at these
        // files for its own reasons, and this pins the helper's own messages.
        let mut short_vp8x = Vec::new();
        append_webp_chunk(&mut short_vp8x, b"VP8X", &[0; 6]);
        let mut short_vp8 = Vec::new();
        append_webp_chunk(&mut short_vp8, b"VP8X", &vp8x_payload(false, (16, 16)));
        append_webp_chunk(&mut short_vp8, b"VP8 ", &[0x10, 0, 0, 0x9d, 0x01]);
        let mut short_anmf = Vec::new();
        append_webp_chunk(&mut short_anmf, b"VP8X", &vp8x_payload(true, (16, 16)));
        append_webp_chunk(&mut short_anmf, b"ANMF", &[0; 8]);
        for (name, webp, message) in [
            (
                "VP8X too short for the canvas",
                riff_webp(short_vp8x),
                "too short to hold the canvas size",
            ),
            (
                "VP8 too short for its header",
                riff_webp(short_vp8),
                "VP8 bitstream header is truncated",
            ),
            (
                "ANMF too short for the frame size",
                riff_webp(short_anmf),
                "too short to hold the frame size",
            ),
        ] {
            let error =
                ensure_vp8_matches_enclosing_canvas("x.webp", "image/webp", &webp).expect_err(name);
            assert!(error.to_string().contains(message), "{name}: {error}");
        }
    }

    #[tokio::test]
    async fn high_bit_depth_png_is_refused_when_output_exceeds_cap() {
        // A valid 3400x3400 RGB16 PNG has a decoded output of 3400*3400*6 =
        // 69_360_000 bytes, which exceeds MAX_DECODED_IMAGE_ALLOC_BYTES
        // (67_108_864). The old width*height*4 projection (46 MB) would have
        // admitted it. projected_allocation now calls total_bytes() on the
        // decoder, which uses the actual ColorType byte width (6 for Rgb16),
        // so the image is caught before DynamicImage::from_decoder allocates.
        let png = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
                3400,
                3400,
                image::Rgb([u16::MAX, 0, 0]),
            ))
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("test RGB16 PNG encodes");
            buf.into_inner()
        };

        // Sanity-check that the output byte count really exceeds the cap.
        let rgb16_bytes = u64::from(3400u32) * u64::from(3400u32) * 6;
        assert!(
            rgb16_bytes > MAX_DECODED_IMAGE_ALLOC_BYTES,
            "test fixture must project above the cap: {rgb16_bytes} vs {MAX_DECODED_IMAGE_ALLOC_BYTES}"
        );

        let error =
            validate_image_content("hbd.png", "image/png", &png, AGGREGATE_DECODE_BUDGET_BYTES)
                .await
                .expect_err(
                    "a 3400x3400 RGB16 PNG must be refused before its output buffer is allocated",
                );

        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
        assert!(
            error.to_string().contains("per-image limit"),
            "refusal must name the per-image cap: {error}"
        );

        // An unrelated valid sibling must keep the shared budget intact,
        // because the pre-decode refusal charges nothing.
        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        validate_within_budget("hbd.png", "image/png", &png, &mut budget)
            .await
            .expect_err("high-bit-depth PNG must be refused via validate_within_budget too");
        assert_eq!(
            budget, AGGREGATE_DECODE_BUDGET_BYTES,
            "pre-decode refusal must not charge the shared budget"
        );
    }

    #[tokio::test]
    async fn sub_cap_high_bit_depth_png_charges_its_real_decoded_size() {
        // The success-path counterpart to the admission test above. A valid
        // 1000x1000 RGB16 PNG is 6_000_000 bytes decoded (6 bytes/pixel for
        // ImageRgb16), well under the per-image cap, so it is accepted. The
        // old success path returned width*height*4 = 4_000_000, undercharging
        // the shared aggregate budget by 1.5x on every such image. With
        // max_images as high as 16, repeated undercharging lets a request
        // decode substantially more than the 256 MiB the accounting claims.
        let png = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
                1000,
                1000,
                image::Rgb([u16::MAX, 0, 0]),
            ))
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("test RGB16 PNG encodes");
            buf.into_inner()
        };

        let rgb16_bytes = 1000u64 * 1000 * 6;
        assert!(
            rgb16_bytes < MAX_DECODED_IMAGE_ALLOC_BYTES,
            "this fixture must be accepted, not refused by the per-image cap"
        );

        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        let charged = validate_within_budget("hbd.png", "image/png", &png, &mut budget)
            .await
            .expect("a sub-cap high-bit-depth PNG is a valid image and must be accepted");

        assert_eq!(
            charged, rgb16_bytes,
            "the charge must be the real ImageRgb16 allocation, not a width*height*4 estimate"
        );
        assert_eq!(
            budget,
            AGGREGATE_DECODE_BUDGET_BYTES - rgb16_bytes,
            "the aggregate budget must be debited by the real decoded size"
        );

        // Drive several candidates through the same budget: the running total
        // must track the real cost, so the accounting cannot claim headroom
        // that the decoder has already spent.
        for _ in 0..3 {
            validate_within_budget("hbd.png", "image/png", &png, &mut budget)
                .await
                .expect("further sub-cap candidates remain within the aggregate budget");
        }
        assert_eq!(
            budget,
            AGGREGATE_DECODE_BUDGET_BYTES - rgb16_bytes * 4,
            "four accepted candidates must debit four real allocations"
        );
    }

    #[tokio::test]
    async fn still_alpha_webp_is_refused_before_allocation_when_peak_exceeds_cap() {
        // A valid 2800x2800 lossless alpha WebP: color_type() returns Rgba8
        // (4 B/px), so total_bytes() = 2800²×4 = 31,360,000. The old scratch
        // addend (4 B/px) gave a projection of 62,720,000, below
        // MAX_DECODED_IMAGE_ALLOC_BYTES (67,108,864). The scratch for a
        // lossless still is 5 B/px, which projects 2800²×(4+5) = 70,560,000,
        // above the cap. That is a generous charge for this file: its real
        // decode holds about 4 B/px (measured at 2500 px in
        // `tests/webp_alloc_budget.rs`), so this test pins the projection's
        // verdict, not the decoder's peak. The lossy-with-ALPH case that really
        // needs more is covered by the real files in that binary.
        //
        // The fixture is built from a real encoder so the VP8X alpha flag and
        // the lossless bitstream are consistent with what the decoder checks —
        // a mismatched fixture would fail in a different place.
        let alpha_webp = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                2800,
                2800,
                image::Rgba([255, 0, 0, 128]),
            ))
            .write_to(&mut buf, image::ImageFormat::WebP)
            .expect("test alpha WebP encodes");
            buf.into_inner()
        };

        // Sanity: the old projection would have admitted this image.
        let old_proj = 2800u64 * 2800 * (4 + 4); // output + old scratch
        assert!(
            old_proj < MAX_DECODED_IMAGE_ALLOC_BYTES,
            "old 4B/px scratch would have admitted this: {old_proj} < {MAX_DECODED_IMAGE_ALLOC_BYTES}"
        );
        // Sanity: the corrected projection refuses it.
        let new_proj = 2800u64 * 2800 * (4 + WEBP_STILL_SCRATCH_BYTES_PER_PIXEL);
        assert!(
            new_proj >= MAX_DECODED_IMAGE_ALLOC_BYTES,
            "new scratch must project above the cap: {new_proj} vs {MAX_DECODED_IMAGE_ALLOC_BYTES}"
        );

        let error = validate_image_content(
            "alpha.webp",
            "image/webp",
            &alpha_webp,
            AGGREGATE_DECODE_BUDGET_BYTES,
        )
        .await
        .expect_err("a 2800x2800 alpha WebP must be refused before pixel allocation");

        assert_eq!(multimodal_error_kind(&error), "corrupt_image");
        assert!(
            error.to_string().contains("per-image limit"),
            "refusal must name the per-image cap: {error}"
        );

        // Budget must be untouched — no decoder ran.
        let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;
        validate_within_budget("alpha.webp", "image/webp", &alpha_webp, &mut budget)
            .await
            .expect_err("validate_within_budget must also refuse it");
        assert_eq!(
            budget, AGGREGATE_DECODE_BUDGET_BYTES,
            "pre-decode refusal must not charge the shared budget"
        );
    }

    #[tokio::test]
    async fn multiple_valid_webps_respect_the_aggregate_budget() {
        // Regression for the charge/admission mismatch. Admission deducts the
        // projected peak (output + scratch); the old success path returned only
        // as_bytes().len() (output alone), so the scratch delta was reserved and
        // never credited back and the counter drifted below real consumption.
        //
        // Drive a sequence of candidates through one shared budget, sized so
        // exhaustion is reached in a handful of rounds, and assert three things
        // the single-candidate version could not: every accepted candidate
        // debits at least its projected peak, the running total matches the sum
        // of the charges, and once the remaining budget can no longer fit the
        // projection the next candidate is refused *without* decoding.
        let webp = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                64,
                64,
                image::Rgb([255, 0, 0]),
            ))
            .write_to(&mut buf, image::ImageFormat::WebP)
            .expect("test 64x64 WebP encodes");
            buf.into_inner()
        };

        let proj = projected_allocation("ok.webp", "image/webp", &webp)
            .expect("64x64 WebP must project without error");
        assert!(proj > 0, "projection must be non-zero for the maths below");

        // Room for exactly three candidates, with a remainder too small for a
        // fourth so the exhaustion branch is reached deterministically.
        let mut budget = proj * 3 + proj / 2;
        let starting_budget = budget;

        let (charges, decodes) = counting_decodes(async {
            let mut charges = Vec::new();
            for _ in 0..3 {
                let charged = validate_within_budget("ok.webp", "image/webp", &webp, &mut budget)
                    .await
                    .expect("each candidate fits the remaining budget");
                charges.push(charged);
            }
            charges
        })
        .await;

        for (index, charged) in charges.iter().enumerate() {
            assert!(
                *charged >= proj,
                "candidate {index} must be charged at least its projected peak: \
                 charged={charged} proj={proj}"
            );
        }
        assert_eq!(decodes, 3, "each accepted candidate decodes exactly once");

        let spent: u64 = charges.iter().sum();
        assert_eq!(
            budget,
            starting_budget - spent,
            "the running counter must equal the sum of the real charges"
        );
        assert!(
            budget < proj,
            "the remainder must be too small for another candidate: {budget} vs {proj}"
        );

        // The next candidate cannot fit. It must be refused by the cheap
        // projection check, never by entering full validation.
        let ((), decodes_after) = counting_decodes(async {
            validate_within_budget("ok.webp", "image/webp", &webp, &mut budget)
                .await
                .expect_err("a candidate that no longer fits must be refused");
        })
        .await;
        assert_eq!(
            decodes_after, 0,
            "an over-budget candidate must not reach the decoder"
        );
        assert_eq!(
            budget, 0,
            "aggregate exhaustion closes the budget for the remaining candidates"
        );
    }

    #[tokio::test]
    async fn oversized_webp_canvas_is_refused_before_allocation() {
        // `WebPDecoder` (image 0.25.10) does not override `set_limits`, so
        // `max_alloc` is silently dropped on that path.  The explicit pre-decode
        // guard covers every WebP shape.  A 5000x5000 canvas now projects well
        // above both the per-image cap and the aggregate budget once the
        // decoder-peak scratch is included, so either gate may fire first;
        // what matters is that the image is refused before any allocation.
        for animated in [false, true] {
            let webp = oversized_canvas_webp(animated);

            let error = validate_image_content(
                "big.webp",
                "image/webp",
                &webp,
                AGGREGATE_DECODE_BUDGET_BYTES,
            )
            .await
            .expect_err("a canvas far above the per-image cap must be refused before allocation");

            assert_eq!(
                multimodal_error_kind(&error),
                "corrupt_image",
                "animated={animated}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn oversized_webp_canvas_does_not_close_the_shared_budget() {
        // The per-image cap refusal is an ordinary invalid-image failure, so an
        // unrelated sibling must keep its full budget allowance.
        //
        // Two shapes exercise different code paths through `validate_within_budget`:
        //
        // Still (animated=false): projected ~200 MB, above the 64 MiB per-image cap
        // but below the 256 MiB aggregate gate. Without the per-image guard moved
        // forward the aggregate gate would never be reached, but the refusal
        // happens at `validate_image_content_with_projection` instead. The budget
        // must still be untouched.
        //
        // Animated (animated=true): projected ~525 MB (17 B/px scratch model),
        // above BOTH the 64 MiB per-image cap AND the 256 MiB aggregate gate.
        // Without the per-image guard moved *before* the aggregate check,
        // `validate_within_budget` would zero the budget on the aggregate branch
        // and the PNG sibling below would be refused without ever decoding — this
        // is the specific path the `per_image_cap_refusal` guard was added to fix.
        for animated in [false, true] {
            let webp = oversized_canvas_webp(animated);
            let mut budget = AGGREGATE_DECODE_BUDGET_BYTES;

            validate_within_budget("big.webp", "image/webp", &webp, &mut budget)
                .await
                .expect_err("an over-cap canvas must be refused");

            assert_eq!(
                budget, AGGREGATE_DECODE_BUDGET_BYTES,
                "animated={animated}: nothing was decoded, so the shared budget must be \
                 untouched for siblings"
            );

            let allocation =
                validate_within_budget("ok.png", "image/png", &valid_png(), &mut budget)
                    .await
                    .expect("an unrelated valid sibling must still be admitted");
            assert_eq!(
                budget,
                AGGREGATE_DECODE_BUDGET_BYTES - allocation,
                "animated={animated}: only the sibling's real decode is charged"
            );
        }
    }

    #[tokio::test]
    async fn oversized_animated_webp_in_newer_message_does_not_discard_valid_png_sibling() {
        // Production-path regression for the animated-WebP budget-classification
        // bug: an animated WebP with a canvas projection above both the per-image
        // cap and the aggregate allowance is placed in the newer message so
        // newest-first traversal processes it before the valid PNG in the older
        // message. The PNG must still reach the prepared payload and only "1 of 2"
        // images should be reported as skipped.
        //
        // Without the per-image guard added before the aggregate gate this test
        // fails: `validate_within_budget` zeros `remaining_budget` on the aggregate
        // branch, the PNG then hits the zero-budget early exit and is skipped, and
        // `contains_images` is false.
        let temp = tempfile::tempdir().unwrap();
        let old_png = temp.path().join("old.png");
        let new_webp = temp.path().join("new.webp");
        std::fs::write(&old_png, valid_png()).unwrap();
        // animated=true → projection ≈ 525 MB, above both caps.
        std::fs::write(&new_webp, oversized_canvas_webp(true)).unwrap();

        let history = vec![
            ChatMessage::user(format!("photo [IMAGE:{}]", old_png.display())),
            ChatMessage::user(format!("check this [IMAGE:{}]", new_webp.display())),
        ];
        let (prepared, decodes) = counting_decodes(prepare_messages_for_provider(
            &history,
            &MultimodalConfig::default(),
        ))
        .await;
        let prepared = prepared.expect("an over-cap animated WebP must not abort preparation");

        assert!(
            prepared.contains_images,
            "the valid PNG in the older message must survive the over-cap animated WebP: {:?}",
            prepared
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            prepared.messages.len(),
            2,
            "both messages must be present with original order restored"
        );
        assert!(
            prepared
                .messages
                .iter()
                .any(|m| m.content.contains("could not be loaded")),
            "the newer message must carry the skip note for the over-cap WebP: {:?}",
            prepared
                .messages
                .iter()
                .map(|m| &m.content)
                .collect::<Vec<_>>()
        );
        // The over-cap WebP must have been refused before any pixel decode, so no
        // decode call should have been recorded for it.
        assert_eq!(
            decodes, 1,
            "only the valid PNG should have entered a full decode; the animated WebP \
             must be refused by the per-image header check before decode"
        );
    }

    #[test]
    fn skipped_image_log_attrs_never_carry_the_raw_reference() {
        // The skip event is emitted for untrusted input on a path that now
        // fires far more often (corrupt payloads, over-cap canvases). It must
        // carry only the reference *class*, never the reference: a local path
        // exposes workspace and user naming, a remote URL can carry query
        // credentials or a private endpoint, and a data URI exposes the
        // image/base64 prefix.
        //
        // Asserting on the attrs value rather than on a captured tracing event
        // keeps this deterministic: it needs no global subscriber, so it
        // cannot be silently defeated by whichever test installs one first.
        let ctx = ImageNormalizeCtx {
            message_index: 3,
            role: "user",
        };

        // One reference per source class, each carrying a distinctive secret
        // that must not survive into the event, plus the class the event is
        // still expected to disclose.
        let cases = [
            (
                "/home/alice/s3cr3t-workspace/photo.png",
                "s3cr3t-workspace",
                "local",
            ),
            (
                "https://internal.example.com/img?token=s3cr3t-token",
                "s3cr3t-token",
                "remote",
            ),
            (
                "data:image/png;base64,czNjcjN0LXBheWxvYWQ=",
                "czNjcjN0LXBheWxvYWQ",
                "data",
            ),
        ];

        for (reference, secret, expected_kind) in cases {
            let attrs = skipped_image_log_attrs(
                &ctx,
                reference,
                "corrupt_image",
                Some("decoded canvas exceeds per-image limit"),
            );
            let rendered = attrs.to_string();

            assert!(
                !rendered.contains(secret),
                "the skip event leaked {secret:?} from the raw reference: {rendered}"
            );
            assert!(
                !rendered.contains(reference),
                "the skip event must not carry the reference verbatim: {rendered}"
            );
            // The non-sensitive classification must survive, otherwise this
            // test would pass simply by the event losing all its context.
            assert_eq!(
                attrs.get("source_kind").and_then(|v| v.as_str()),
                Some(expected_kind),
                "the event must keep its non-sensitive source classification: {rendered}"
            );
            assert_eq!(
                attrs.get("error_kind").and_then(|v| v.as_str()),
                Some("corrupt_image"),
                "the event must keep its error classification: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn corrupt_data_uri_is_skipped() {
        let b64 = STANDARD.encode([0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']);
        let history = vec![ChatMessage::user(format!(
            "look [IMAGE:data:image/png;base64,{b64}]"
        ))];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .expect("corrupt data URI must not fail preparation");

        assert!(!prepared.contains_images);
        assert!(prepared.messages[0].content.contains("could not be loaded"));
    }

    #[test]
    fn parse_image_markers_collapses_line_wrapped_path() {
        // Terminal-wrapped paste: a long path split across two rows with
        // leading indentation should be recovered into the original path.
        let input = "from the logs whether the agent emits\n  [IMAGE:/home/zeroclaw_user/.zeroclaw/workspace/signal_i\n  nbound/attachment.jpg] (which the\n  channel resolves)";
        let (_, refs) = parse_image_markers(input);
        assert_eq!(refs.len(), 1);
        assert_eq!(
            refs[0],
            "/home/zeroclaw_user/.zeroclaw/workspace/signal_inbound/attachment.jpg"
        );
    }

    #[test]
    fn parse_image_markers_leaves_placeholder_markers_as_literal_text() {
        // Illustrative markdown like `[IMAGE:...]` or `[IMAGE:<path>]`
        // (e.g. in agent-authored prose the user quotes back) is not a
        // loadable reference and must stay as literal text — otherwise the
        // multimodal loader errors every turn the conversation replays.
        let input = "example: `[IMAGE:...]` or `[IMAGE:<path>]` or `[IMAGE:example.png]`";
        let (cleaned, refs) = parse_image_markers(input);
        assert!(
            refs.is_empty(),
            "no placeholder should be treated as a loadable ref, got: {refs:?}"
        );
        assert!(cleaned.contains("[IMAGE:...]"));
        assert!(cleaned.contains("[IMAGE:<path>]"));
        assert!(cleaned.contains("[IMAGE:example.png]"));
    }

    #[test]
    fn parse_image_markers_preserves_spaces_in_path() {
        // Spaces within a single-line marker are legitimate (paths can
        // contain spaces) and must survive unchanged.
        let input = "look at [IMAGE:/tmp/my photos/beetle.png] please";
        let (_, refs) = parse_image_markers(input);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0], "/tmp/my photos/beetle.png");
    }

    #[test]
    fn parse_image_markers_keeps_invalid_empty_marker() {
        let input = "hello [IMAGE:] world";
        let (cleaned, refs) = parse_image_markers(input);

        assert_eq!(cleaned, "hello [IMAGE:] world");
        assert!(refs.is_empty());
    }

    #[test]
    fn parse_image_markers_refuses_over_ceiling_marker_without_owning_it() {
        // The parser copies a candidate span (twice, for a line-wrapped marker)
        // before any downstream ceiling can see it, so the span itself has to be
        // bounded here. A loadable over-ceiling marker is replaced by fixed
        // text and never becomes a candidate.
        //
        // Both shapes are covered because they take different paths inside
        // `collapse_wrapped_marker`: the single-line path allocates once, the
        // wrapped path allocates a build buffer *and* a trimmed copy.
        let oversized_payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);

        for (label, payload) in [
            ("single-line", oversized_payload.clone()),
            // Newlines force the wrapped branch, which is the costlier one.
            ("wrapped", format!("{oversized_payload}\n  continued")),
        ] {
            let input = format!("before [IMAGE:data:image/png;base64,{payload}] after");
            let (cleaned, refs) = parse_image_markers(&input);

            assert!(
                refs.is_empty(),
                "{label}: an over-ceiling marker must never become a candidate"
            );
            assert!(
                cleaned.contains(REJECTED_IMAGE_MARKER_NOTE),
                "{label}: an over-ceiling marker must become a bounded note"
            );
            assert!(
                !cleaned.contains("data:image") && !cleaned.contains(&oversized_payload[..128]),
                "{label}: the cleaned output must not retain the raw marker"
            );
        }

        let unterminated = format!("before [IMAGE:data:image/png;base64,{oversized_payload}");
        let (cleaned, refs) = parse_image_markers(&unterminated);
        assert!(refs.is_empty());
        assert!(cleaned.contains(REJECTED_IMAGE_MARKER_NOTE));
        assert!(!cleaned.contains("data:image"));

        // A marker at the ceiling is still accepted, so the guard rejects only
        // what is genuinely past it.
        let at_ceiling = "A".repeat(MAX_IMAGE_MARKER_BYTES - "data:image/png;base64,".len());
        let input = format!("[IMAGE:data:image/png;base64,{at_ceiling}]");
        let (_, refs) = parse_image_markers(&input);
        assert_eq!(
            refs.len(),
            1,
            "a marker exactly at the ceiling must still be extracted"
        );
    }

    #[test]
    fn scan_mode_counts_under_ceiling_markers_without_owning_them() {
        // The over-ceiling test above proves a single oversized span is
        // refused before `collapse_wrapped_marker` runs. This one pins the
        // other half of the ownership boundary: markers *under* the ceiling
        // stay unowned while counting, so several large-but-legal markers
        // cannot allocate through a count — only the later, cap-chosen
        // normalization pass may own them.
        let payload = "A".repeat(30 * 1024 * 1024);
        let input = format!(
            "one [IMAGE:data:image/png;base64,{payload}] two [IMAGE:data:image/png;base64,{payload}]"
        );

        let scanned = parse_image_markers_inner(&input, ParseMode::Scan);
        assert_eq!(scanned.loadable_count, 2, "both markers count as loadable");
        assert_eq!(
            scanned.rejected_count, 0,
            "neither marker is over the ceiling"
        );
        assert!(
            scanned.refs.is_empty(),
            "the scan must not own any candidate body"
        );
        assert!(
            scanned.cleaned.is_empty(),
            "the scan must not build cleaned text"
        );

        // The collecting mode owns exactly the loadable set, and its count
        // agrees with what was collected — counting can never disagree with
        // selection because both read the same classifier.
        let collected = parse_image_markers_inner(&input, ParseMode::RewriteAndCollect);
        assert_eq!(collected.loadable_count, collected.refs.len());
        assert_eq!(collected.refs.len(), 2);

        // Rewriting without collecting (stale-history strips) owns nothing
        // either, while still removing the markers from the text.
        let rewritten = parse_image_markers_inner(&input, ParseMode::RewriteOnly);
        assert_eq!(rewritten.loadable_count, 2);
        assert!(rewritten.refs.is_empty());
        assert!(
            !rewritten.cleaned.contains("data:image"),
            "the rewrite must remove the loadable markers"
        );
    }

    #[test]
    fn marker_span_classification_matches_the_collapsed_reference() {
        // `marker_span_class` decides from a bounded collapsed prefix so no
        // mode ever owns a span just to classify it. That is sound only while
        // every *legal* reference shape is decided within the prefix limit —
        // the longest is a UNC path with a maximal-length (253-byte) DNS
        // hostname, which needs 257 bytes to find the share delimiter. Pin
        // the equivalence for that boundary and the common shapes.
        let mut shapes: Vec<String> = [
            "/absolute/path.png",
            "http://example.com/a.png",
            "https://example.com/b.webp",
            "data:image/png;base64,iVBORw0KGgo=",
            "C:\\Users\\share\\c.png",
            "D:/data/d.png",
            "not a reference",
            "relative/path.png",
            "   ",
            "",
        ]
        .iter()
        .map(|shape| shape.to_string())
        .collect();
        shapes.push(format!(r"\\{}\share\e.png", "s".repeat(253)));
        shapes.push(format!(r"\\{}\share", "s".repeat(253)));
        shapes.push(format!(r"\\{}\share\f.png", "s".repeat(15)));
        for shape in &shapes {
            assert_eq!(
                matches!(marker_span_class(shape), MarkerSpanClass::Loadable),
                is_loadable_image_reference(&collapse_wrapped_marker(shape)),
                "span classification must match the collapsed reference for {shape:?}"
            );
        }

        // Beyond the prefix limit a UNC-shaped span is *undecidable*: the
        // full collapsed check would accept it as a reference (the server
        // name has no length limit there), but deciding that from the span
        // itself would mean owning it. The classifier refuses instead of
        // guessing prose — the divergence can never forward an
        // image-shaped body as provider-visible text, and the equivalence
        // above covers every legal shape, so only an absurd one (a server
        // name beyond any hostname limit) can land here.
        let absurd_unc = format!(r"\\{}\share\g.png", "s".repeat(600));
        assert!(matches!(
            marker_span_class(&absurd_unc),
            MarkerSpanClass::Undecidable
        ));
        assert!(is_loadable_image_reference(&collapse_wrapped_marker(
            &absurd_unc
        )));

        // A short UNC span with no share is decided, not undecidable: the
        // whole span fits in the prefix, so the full-check answer is
        // available — it is prose.
        let short_serverless = format!(r"\\{}", "s".repeat(20));
        assert!(matches!(
            marker_span_class(&short_serverless),
            MarkerSpanClass::Prose
        ));
        assert!(!is_loadable_image_reference(&collapse_wrapped_marker(
            &short_serverless
        )));

        // A line-wrapped marker classifies through the collapse-equivalent
        // prefix path, not the raw text with the newline still in it.
        let wrapped = "data:image/png;base64,iVBO\n  Rw0KGgo=";
        assert!(matches!(
            marker_span_class(wrapped),
            MarkerSpanClass::Loadable
        ));
        assert_eq!(
            matches!(marker_span_class(wrapped), MarkerSpanClass::Loadable),
            is_loadable_image_reference(&collapse_wrapped_marker(wrapped))
        );

        // Leading whitespace never consumes prefix budget: the full check
        // trims the collapsed candidate, so a span padded past the limit must
        // still classify by what follows the padding. Before this rule the
        // prefix filled with spaces, trimmed to empty, and classified as
        // prose — forwarding a valid reference verbatim and, for an
        // image-shaped oversized span, its whole body.
        let short_padded_unc = format!(r"\\{}\share\h.png", "s".repeat(15));
        for padded in [
            format!("{}{}", " ".repeat(600), "/padded/absolute.png"),
            format!(
                "{}{}",
                " ".repeat(600),
                "data:image/png;base64,iVBORw0KGgo="
            ),
            format!("{}{}", " ".repeat(600), short_padded_unc),
        ] {
            assert!(matches!(
                marker_span_class(&padded),
                MarkerSpanClass::Loadable
            ));
            assert!(is_loadable_image_reference(&collapse_wrapped_marker(
                &padded
            )));
        }
        // Padding in front of an undecidable UNC still lands on the refusal
        // path, not on prose: the spaces are skipped before the `\\` shape
        // is examined.
        let absurd_unc = format!(r"\\{}\share\g.png", "s".repeat(600));
        let padded_absurd_unc = format!("{}{}", " ".repeat(600), absurd_unc);
        assert!(matches!(
            marker_span_class(&padded_absurd_unc),
            MarkerSpanClass::Undecidable
        ));
    }

    #[tokio::test]
    async fn undecidable_unc_markers_never_reach_provider_text() {
        // Regression for the ambiguous-UNC bypass: a marker whose server
        // component pushes the share separator past the classifier's bounded
        // prefix used to classify as prose, and prose markers are preserved
        // verbatim — so an image-shaped span of nearly `MAX_IMAGE_MARKER_BYTES`
        // was forwarded into provider-visible text while the scan counted
        // neither a loadable nor a rejected image, letting the no-image fast
        // path return the raw body untouched. Both the over-ceiling and the
        // under-ceiling shape must land on the fixed refusal note instead,
        // with nothing spent on decoding.
        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let oversized_marker = format!(r"[IMAGE:\\{}\share\a.png{}]", "s".repeat(600), payload);
        let under_ceiling_marker = format!(r"[IMAGE:\\{}\share\b.png]", "s".repeat(600));

        let messages = vec![ChatMessage::user(format!(
            "screenshot {oversized_marker} and {under_ceiling_marker}"
        ))];

        let ((result, base64_decodes), pixel_decodes) = counting_base64_decodes(async {
            counting_decodes(async {
                prepare_messages_for_provider(&messages, &MultimodalConfig::default())
                    .await
                    .expect("preparation must not hard-fail on refused markers")
            })
            .await
        })
        .await;

        let content = &result.messages[0].content;
        assert!(
            content.contains("screenshot"),
            "surrounding prose must survive"
        );
        assert_eq!(
            content.matches(REJECTED_IMAGE_MARKER_NOTE).count(),
            2,
            "both undecidable UNC markers must be replaced by the refusal note"
        );
        assert!(
            !content.contains(r"\share\"),
            "no part of the undecidable UNC bodies may survive: {content}"
        );
        assert!(
            !content.contains("data:image") && !content.contains(&payload[..128]),
            "the raw oversized body must not reach provider-visible content"
        );
        assert_eq!(base64_decodes, 0, "nothing is base64-decoded");
        assert_eq!(pixel_decodes, 0, "no decode budget is consumed");
    }

    #[tokio::test]
    async fn space_padded_references_classify_by_content_not_padding() {
        // Regression for the leading-whitespace bypass: the bounded prefix
        // classifier used to let leading spaces consume its budget, so a
        // reference padded past the prefix limit classified as prose — a
        // valid image was forwarded verbatim instead of normalized, and an
        // oversized image-shaped span took the same prose path with its whole
        // body. Padding is now free: the padded valid reference normalizes,
        // and the padded oversized marker lands on the refusal note.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("padded.png");
        std::fs::write(&image_path, valid_png()).unwrap();
        let padding = " ".repeat(600);

        let valid_marker = format!("[IMAGE:{padding}{}]", image_path.display());
        let valid_messages = vec![ChatMessage::user(format!("look {valid_marker}"))];
        let prepared = prepare_messages_for_provider(&valid_messages, &MultimodalConfig::default())
            .await
            .expect("a padded but valid reference must prepare normally");
        assert!(
            prepared.contains_images,
            "the padded reference must normalize rather than pass through as prose"
        );
        assert!(
            prepared.messages[0]
                .content
                .contains("data:image/png;base64,"),
            "the image must reach the provider as a data URI: {}",
            prepared.messages[0].content
        );

        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let oversized_marker = format!("[IMAGE:{padding}/tmp/{payload}.png]");
        let oversized_messages = vec![ChatMessage::user(format!("shot {oversized_marker}"))];

        let ((result, base64_decodes), pixel_decodes) = counting_base64_decodes(async {
            counting_decodes(async {
                prepare_messages_for_provider(&oversized_messages, &MultimodalConfig::default())
                    .await
                    .expect("preparation must not hard-fail on a refused marker")
            })
            .await
        })
        .await;

        let content = &result.messages[0].content;
        assert!(content.contains("shot"), "surrounding prose must survive");
        assert!(
            content.contains(REJECTED_IMAGE_MARKER_NOTE),
            "the padded oversized marker must land on the refusal note: {content}"
        );
        assert!(
            !content.contains("data:image") && !content.contains(&payload[..128]),
            "the raw padded body must not reach provider-visible content"
        );
        assert_eq!(base64_decodes, 0, "nothing is base64-decoded");
        assert_eq!(pixel_decodes, 0, "no decode budget is consumed");
    }

    #[tokio::test]
    async fn prepare_messages_normalizes_local_image_to_data_uri() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("sample.png");

        // Minimal PNG signature bytes are enough for MIME detection.
        std::fs::write(&image_path, valid_png()).unwrap();

        let messages = vec![ChatMessage::user(format!(
            "Please inspect this screenshot [IMAGE:{}]",
            image_path.display()
        ))];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();

        assert!(prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);

        let (cleaned, refs) = parse_image_markers(&prepared.messages[0].content);
        assert_eq!(cleaned, "Please inspect this screenshot");
        assert_eq!(refs.len(), 1);
        assert!(refs[0].starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn prepare_messages_keeps_marker_free_user_text_verbatim_beside_an_image() {
        // An image anywhere in the history sends every user message through
        // full preparation. Messages without a loadable marker must still
        // leave it unchanged: leading indentation of pasted code and
        // trailing newlines are content.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("sample.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let pasted_code = "    fn indented() {\n        body();\n    }\n\n";
        let placeholder = format!("  see {IMAGE_MARKER_PREFIX}<path>] in the docs  \n");
        let messages = vec![
            ChatMessage::user(pasted_code),
            ChatMessage::user(placeholder.clone()),
            ChatMessage::user(format!(
                "and this {IMAGE_MARKER_PREFIX}{}]",
                image_path.display()
            )),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();

        assert!(prepared.contains_images, "the real image must survive");
        assert_eq!(prepared.messages.len(), 3);
        assert_eq!(prepared.messages[0].content, pasted_code);
        assert_eq!(prepared.messages[1].content, placeholder);
    }

    #[tokio::test]
    async fn prepare_messages_rewrites_rejected_marker_in_user_text_beside_an_image() {
        // The verbatim pass-through covers text without a refused marker
        // only. A user message whose sole marker is refused still dispatches
        // the rewrite, never the raw marker body.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("sample.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let data_uri_head = concat!("data:image/png", ";base64,");
        let messages = vec![
            ChatMessage::user(format!(
                "  look {IMAGE_MARKER_PREFIX}{data_uri_head}{payload}]"
            )),
            ChatMessage::user(format!(
                "and this {IMAGE_MARKER_PREFIX}{}]",
                image_path.display()
            )),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("a refused marker must not fail preparation");

        assert!(prepared.contains_images, "the real image must survive");
        let rewritten = &prepared.messages[0].content;
        assert!(rewritten.contains("look"));
        assert!(rewritten.contains(REJECTED_IMAGE_MARKER_NOTE));
        assert!(!rewritten.contains(&payload[..128]));
    }

    #[tokio::test]
    async fn prepare_messages_normalizes_tool_message_local_image_to_data_uri() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("tool-sample.png");

        std::fs::write(&image_path, valid_png()).unwrap();

        let body = "<tool_result name=\"image_gen\">\nGenerated image\n</tool_result>".to_string();
        let messages = vec![ChatMessage::tool(native_carrier(
            "tc1",
            &body,
            &[image_path.display().to_string()],
        ))];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();

        assert!(prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);
        assert_eq!(prepared.messages[0].role, "tool");

        let refs = carrier_image_targets(&prepared.messages[0].content);
        assert_eq!(refs.len(), 1);
        assert!(refs[0].starts_with("data:image/png;base64,"));
        // The body survives normalization byte for byte.
        let parsed =
            zeroclaw_api::tool_carrier::parse_native_tool_carrier(&prepared.messages[0].content)
                .expect("prepared carrier must parse");
        assert_eq!(parsed.text, body);
        assert!(!parsed.text.contains("data:image/png;base64,"));
        assert!(!parsed.text.contains("tool-sample.png"));
    }

    #[tokio::test]
    async fn prepare_messages_keeps_native_tool_result_json_valid_when_over_the_image_cap() {
        // Regression: partial trimming used to parse markers out of the whole
        // serialized envelope and append the retained ones after the closing
        // brace, so the tool result stopped being JSON and the provider
        // serializers lost `tool_call_id`. Five images against the default cap
        // of four is enough to force a partial trim.
        let temp = tempfile::tempdir().unwrap();
        let mut marker_paths = Vec::new();
        for index in 0..5 {
            let image_path = temp.path().join(format!("shot-{index}.png"));
            // A real decodable PNG: content validation rejects bytes that
            // only carry the magic signature, so the retained images must
            // actually load for the assertions below to hold.
            std::fs::write(&image_path, valid_png()).unwrap();
            marker_paths.push(image_path.display().to_string());
        }

        let attachments: Vec<_> = marker_paths
            .iter()
            .map(|t| image_marker(t.clone()))
            .collect();
        let native_tool_content = serde_json::json!({
            "tool_call_id": "tc-overflow",
            "tool_name": "screenshot",
            "content": "captured five screenshots",
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
        })
        .to_string();

        let config = MultimodalConfig::default();
        let prepared =
            prepare_messages_for_provider(&[ChatMessage::tool(native_tool_content)], &config)
                .await
                .expect("preparation should succeed for an over-cap native tool result");

        assert_eq!(prepared.messages[0].role, "tool");
        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("an over-cap tool result must still be valid JSON");

        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc-overflow"),
            "tool_call_id must survive trimming so the provider can emit a native tool result"
        );
        assert_eq!(
            value.get("tool_name").and_then(|v| v.as_str()),
            Some("screenshot"),
            "other envelope metadata must survive trimming"
        );

        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content must remain a JSON string");
        assert!(
            inner.contains("captured five"),
            "surrounding text must survive trimming"
        );
        assert_eq!(
            inner, "captured five screenshots",
            "the body is never rewritten by normalization or trimming"
        );

        let refs = carrier_image_targets(&prepared.messages[0].content);
        assert_eq!(
            refs.len(),
            images_kept_under_cap(5, config.max_images),
            "exactly the budgeted images are retained, in the attachments array"
        );
        assert!(
            refs.iter()
                .all(|reference| reference.starts_with("data:image/png;base64,")),
            "retained images stay normalized data URIs"
        );
    }

    #[tokio::test]
    async fn prepare_messages_preserves_native_tool_result_json_shape() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("native-tool-result.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let native_tool_content =
            native_carrier("tc1", "see attached", &[image_path.display().to_string()]);

        let messages = vec![ChatMessage::tool(native_tool_content)];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("preparation should succeed for native tool-result JSON");

        assert!(prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);
        assert_eq!(prepared.messages[0].role, "tool");

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("prepared tool message must remain valid JSON");

        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc1"),
            "tool_call_id must survive multimodal preprocessing unchanged"
        );

        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content must remain a JSON string");
        assert_eq!(
            inner, "see attached",
            "the body must survive normalization byte for byte"
        );
        let refs = carrier_image_targets(&prepared.messages[0].content);
        assert_eq!(refs.len(), 1);
        assert!(
            refs[0].starts_with("data:image/png;base64,"),
            "the declared local image is rewritten to a data URI in the attachments array"
        );
        assert!(
            !inner.contains("native-tool-result.png"),
            "raw local path must not leak into the body"
        );
    }

    #[tokio::test]
    async fn prepare_messages_preserves_native_tool_json_when_image_is_skipped() {
        let native_tool_content = native_carrier(
            "tc1",
            "generated screenshot",
            &["https://example.com/missing.png".to_string()],
        );

        let prepared = prepare_messages_for_provider(
            &[ChatMessage::tool(native_tool_content)],
            &MultimodalConfig::default(),
        )
        .await
        .expect("skipped native tool image should not fail message preparation");

        assert!(!prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("native tool result must remain valid JSON");
        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc1")
        );

        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert!(inner.contains("generated screenshot"));
        assert!(inner.contains("1 attached image(s) could not be loaded"));
        assert!(!inner.contains("[IMAGE:"));
        assert!(!inner.contains("https://example.com/missing.png"));
        assert!(
            carrier_image_targets(&prepared.messages[0].content).is_empty(),
            "the skipped entry drops out of the attachments array"
        );
    }

    #[tokio::test]
    async fn prepare_messages_preserves_native_tool_json_with_mixed_images() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("mixed-native-tool-result.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let native_tool_content = native_carrier(
            "tc1",
            "generated",
            &[
                image_path.display().to_string(),
                "https://example.com/missing.png".to_string(),
            ],
        );

        let prepared = prepare_messages_for_provider(
            &[ChatMessage::tool(native_tool_content)],
            &MultimodalConfig::default(),
        )
        .await
        .expect("valid native tool image should survive while bad ref is skipped");

        assert!(prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("native tool result must remain valid JSON");
        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc1")
        );

        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert_eq!(
            inner, "generated\n\nNote: 1 of 2 attached image(s) could not be loaded.",
            "the body keeps its text and gains the load-failure note"
        );
        let refs = carrier_image_targets(&prepared.messages[0].content);
        assert_eq!(refs.len(), 1);
        assert!(refs[0].starts_with("data:image/png;base64,"));
        assert!(!inner.contains("mixed-native-tool-result.png"));
        assert!(!inner.contains("https://example.com/missing.png"));
    }

    #[tokio::test]
    async fn prepare_messages_strips_stale_native_tool_result_images() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("stale-native-tool-result.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let native_tool_content = native_carrier(
            "tc1",
            "generated screenshot",
            &[image_path.display().to_string()],
        );

        let messages = vec![
            ChatMessage::tool(native_tool_content),
            ChatMessage::assistant("I generated the screenshot.".to_string()),
            ChatMessage::user("What happened next?".to_string()),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("preparation should strip stale tool images without loading them");

        assert!(
            !prepared.contains_images,
            "stale tool-result images should not keep the request in vision mode"
        );

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("stale native tool result should remain valid JSON");
        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc1")
        );

        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert_eq!(inner, "generated screenshot");
        let parsed =
            zeroclaw_api::tool_carrier::parse_native_tool_carrier(&prepared.messages[0].content)
                .expect("stripped carrier must still parse");
        assert!(parsed.declared);
        assert!(
            parsed.attachments.is_empty(),
            "the stale strip empties the attachments array at the fixed position"
        );
        assert!(!inner.contains("data:image"));
        assert!(!inner.contains("stale-native-tool-result.png"));
    }

    #[tokio::test]
    async fn prepare_messages_strips_stale_prompt_tool_result_images() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("stale-prompt-tool-result.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let body = "<tool_result name=\"image_gen\">Generated</tool_result>";
        let messages = vec![
            ChatMessage::user(prompt_carrier(body, &[image_path.display().to_string()])),
            ChatMessage::assistant("I generated the screenshot.".to_string()),
            ChatMessage::user("Continue.".to_string()),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("preparation should strip stale prompt-mode tool images");

        assert!(!prepared.contains_images);
        let parsed =
            zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&prepared.messages[0].content)
                .expect("stripped prompt carrier must still parse");
        assert!(parsed.declared);
        assert!(
            parsed.attachments.is_empty(),
            "the stale strip rewrites the count header to zero"
        );
        assert_eq!(parsed.text, body, "the body survives the stale strip");
        assert!(!prepared.messages[0].content.contains("data:image"));
        assert!(
            !prepared.messages[0]
                .content
                .contains("stale-prompt-tool-result.png")
        );
    }

    #[tokio::test]
    async fn stale_native_tool_result_replays_without_over_ceiling_attachment() {
        // Regression for the stale-replay bypass, on the attachment-identity
        // contract: an oversized image reference can only arrive as a
        // DECLARED attachment (a marker in a legacy carrier body is text and
        // replays verbatim by design). The stale replay empties the declared
        // list without touching the body, so the oversized target must not
        // survive, and no decode of it may ever run.
        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let oversized_uri = format!("data:image/png;base64,{payload}");
        let native_tool_content = native_carrier("tc1", "screenshot", &[oversized_uri]);

        // The later plain user turn makes the tool result stale and leaves
        // the history with no counted image, so preparation takes the
        // no-image fast path — exactly the route that used to forward the
        // raw marker.
        let messages = vec![
            ChatMessage::tool(native_tool_content),
            ChatMessage::user("What did you see?".to_string()),
        ];

        let ((result, base64_decodes), pixel_decodes) = counting_base64_decodes(async {
            counting_decodes(async {
                prepare_messages_for_provider(&messages, &MultimodalConfig::default())
                    .await
                    .expect("preparation must not hard-fail on a refused attachment")
            })
            .await
        })
        .await;

        let value: serde_json::Value = serde_json::from_str(&result.messages[0].content)
            .expect("stale native tool result should remain valid JSON");
        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert!(
            inner.contains("screenshot"),
            "surrounding prose must survive"
        );
        assert!(
            carrier_image_targets(&result.messages[0].content).is_empty(),
            "the oversized attachment must not survive the stale replay"
        );
        assert!(
            !result.messages[0].content.contains(&payload[..128]),
            "the raw oversized payload must not survive the stale replay"
        );
        assert_eq!(
            base64_decodes, 0,
            "rejection must happen before base64 decoding"
        );
        assert_eq!(
            pixel_decodes, 0,
            "rejection must happen before any pixel decode"
        );
    }

    #[tokio::test]
    async fn native_tool_result_preserves_envelope_when_image_is_rejected() {
        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let oversized_uri = format!("data:image/png;base64,{payload}");
        let native_tool_content = native_carrier("tc-envelope", "screenshot", &[oversized_uri]);

        let prepared = prepare_messages_for_provider(
            &[ChatMessage::tool(native_tool_content)],
            &MultimodalConfig::default(),
        )
        .await
        .expect("rejected image should degrade without failing preparation");

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("native tool-result envelope must remain valid JSON");
        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc-envelope")
        );
        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert!(inner.contains("screenshot"));
        assert!(
            inner.contains("could not be loaded"),
            "the refusal note must reach the model: {inner}"
        );
        assert!(
            !inner.contains("data:image"),
            "a rejected attachment yields no image block"
        );
        assert!(
            !prepared.messages[0].content.contains(&payload[..128]),
            "the raw oversized payload must not survive the rejection"
        );
    }

    #[tokio::test]
    async fn stale_prompt_tool_result_replays_without_over_ceiling_attachment_in_full_preparation()
    {
        // The in-loop replay branch strips stale carriers on the *full*
        // preparation path too: the second route to the same helper, on the
        // prompt shape. A later user image keeps that path live while the
        // stale prompt carrier declares the oversized attachment; the replay
        // empties its declared list, so the raw target never reaches a
        // provider.
        let temp = tempfile::tempdir().unwrap();
        let fresh_path = temp.path().join("fresh-user-image.png");
        std::fs::write(&fresh_path, valid_png()).unwrap();

        let payload = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let oversized_uri = format!("data:image/png;base64,{payload}");
        let messages = vec![
            ChatMessage::user(prompt_carrier("Generated", &[oversized_uri])),
            ChatMessage::user(format!(
                "and here is a fresh one [IMAGE:{}]",
                fresh_path.display()
            )),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("preparation must not hard-fail on a refused attachment");

        assert!(
            prepared.contains_images,
            "the fresh valid image must survive"
        );
        let stale = &prepared.messages[0].content;
        assert!(
            stale.contains("Generated"),
            "the stale carrier keeps its prose"
        );
        assert!(
            !stale.contains(&payload[..128]),
            "the oversized attachment must not survive the stale replay"
        );
    }

    #[tokio::test]
    async fn prepare_messages_strips_stale_tool_image_while_normalizing_current_user_image() {
        let temp = tempfile::tempdir().unwrap();
        let stale_path = temp.path().join("stale-tool-result.png");
        let fresh_path = temp.path().join("fresh-user-image.png");
        let png = valid_png();
        std::fs::write(&stale_path, &png).unwrap();
        std::fs::write(&fresh_path, &png).unwrap();

        let native_tool_content = native_carrier(
            "tc1",
            "generated screenshot",
            &[stale_path.display().to_string()],
        );

        let messages = vec![
            ChatMessage::tool(native_tool_content),
            ChatMessage::assistant("I generated the screenshot.".to_string()),
            ChatMessage::user(format!("Now inspect this [IMAGE:{}]", fresh_path.display())),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("preparation should strip stale tool images and normalize current user image");

        assert!(prepared.contains_images);

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[0].content)
            .expect("stale native tool result should remain valid JSON");
        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert_eq!(inner, "generated screenshot");
        assert!(
            carrier_image_targets(&prepared.messages[0].content).is_empty(),
            "the stale tool image is stripped from the attachments array"
        );
        assert!(!inner.contains("data:image"));
        assert!(!inner.contains("stale-tool-result.png"));

        let (cleaned, refs) = parse_image_markers(&prepared.messages[2].content);
        assert_eq!(cleaned, "Now inspect this");
        assert_eq!(refs.len(), 1);
        assert!(refs[0].starts_with("data:image/png;base64,"));
        assert!(
            !prepared.messages[2]
                .content
                .contains("fresh-user-image.png")
        );
    }

    #[tokio::test]
    async fn prepare_messages_keeps_tool_image_after_unrelated_tool_call_in_same_turn() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("same-turn-tool-result.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let image_tool_content = native_carrier(
            "tc_image",
            "generated screenshot",
            &[image_path.display().to_string()],
        );
        let weather_tool_content = native_carrier("tc_weather", "Sunny, 25C", &[]);

        let messages = vec![
            ChatMessage::user("Take a screenshot, then check the weather.".to_string()),
            ChatMessage::assistant(
                serde_json::json!({
                    "content": "",
                    "tool_calls": [
                        {"id": "tc_image", "name": "screenshot", "arguments": "{}"}
                    ]
                })
                .to_string(),
            ),
            ChatMessage::tool(image_tool_content),
            ChatMessage::assistant(
                serde_json::json!({
                    "content": "",
                    "tool_calls": [
                        {"id": "tc_weather", "name": "weather", "arguments": "{}"}
                    ]
                })
                .to_string(),
            ),
            ChatMessage::tool(weather_tool_content),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("tool images stay live for the user turn that produced them");

        assert!(
            prepared.contains_images,
            "an image tool result followed by an unrelated tool result in the same turn must stay normalized"
        );

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[2].content)
            .expect("tool result should remain valid JSON");
        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc_image")
        );
        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert_eq!(inner, "generated screenshot");
        // The declared attachment is rewritten to a data URI in place, so the
        // raw filesystem path is gone from the whole message.
        let refs = carrier_image_targets(&prepared.messages[2].content);
        assert_eq!(refs.len(), 1);
        assert!(refs[0].starts_with("data:image/png;base64,"));
        assert!(
            !prepared.messages[2]
                .content
                .contains("same-turn-tool-result.png")
        );
    }

    #[tokio::test]
    async fn prepare_messages_strips_tool_image_after_next_user_message() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("same-turn-tool-result.png");
        let png = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        std::fs::write(&image_path, png).unwrap();

        let image_tool_content = native_carrier(
            "tc_image",
            "generated screenshot",
            &[image_path.display().to_string()],
        );
        let weather_tool_content = native_carrier("tc_weather", "Sunny, 25C", &[]);

        let messages = vec![
            ChatMessage::user("Take a screenshot, then check the weather.".to_string()),
            ChatMessage::assistant(
                serde_json::json!({
                    "content": "",
                    "tool_calls": [
                        {"id": "tc_image", "name": "screenshot", "arguments": "{}"}
                    ]
                })
                .to_string(),
            ),
            ChatMessage::tool(image_tool_content),
            ChatMessage::assistant(
                serde_json::json!({
                    "content": "",
                    "tool_calls": [
                        {"id": "tc_weather", "name": "weather", "arguments": "{}"}
                    ]
                })
                .to_string(),
            ),
            ChatMessage::tool(weather_tool_content),
            ChatMessage::user("What did you find?".to_string()),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("stale tool images should strip without loading them");

        assert!(
            !prepared.contains_images,
            "once the next user message arrives the turn's tool images are stale"
        );

        let value: serde_json::Value = serde_json::from_str(&prepared.messages[2].content)
            .expect("stale native tool result should remain valid JSON");
        assert_eq!(
            value.get("tool_call_id").and_then(|v| v.as_str()),
            Some("tc_image")
        );
        let inner = value
            .get("content")
            .and_then(|v| v.as_str())
            .expect("content should remain a JSON string");
        assert_eq!(inner, "generated screenshot");
        assert!(
            carrier_image_targets(&prepared.messages[2].content).is_empty(),
            "the turn's tool images are stale once the next user message arrives"
        );
        assert!(!inner.contains("data:image"));
        assert!(!inner.contains("same-turn-tool-result.png"));

        let weather_value: serde_json::Value = serde_json::from_str(&prepared.messages[4].content)
            .expect("the text-only tool result should remain valid JSON");
        assert_eq!(
            weather_value.get("content").and_then(|v| v.as_str()),
            Some("Sunny, 25C")
        );
    }

    #[tokio::test]
    async fn prepare_messages_keeps_prompt_mode_tool_images_within_turn() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("same-turn-prompt-tool-result.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let body = "<tool_result name=\"image_gen\">Generated</tool_result>";
        let messages = vec![
            ChatMessage::user("Compare these two.".to_string()),
            ChatMessage::user(prompt_carrier(body, &[image_path.display().to_string()])),
            ChatMessage::user(prompt_carrier(
                "<tool_result name=\"weather\">Sunny, 25C</tool_result>",
                &[],
            )),
        ];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("prompt-mode tool images stay live for the user turn that produced them");

        assert!(
            prepared.contains_images,
            "an earlier prompt-mode tool-result carrier in the same turn must stay normalized"
        );

        let parsed =
            zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&prepared.messages[1].content)
                .expect("prepared prompt carrier must parse");
        assert_eq!(parsed.text, body);
        let refs: Vec<String> = parsed
            .attachments
            .into_iter()
            .filter(|m| m.kind == zeroclaw_api::media::AttachmentKind::Image)
            .map(|m| m.target)
            .collect();
        assert_eq!(refs.len(), 1);
        assert!(refs[0].starts_with("data:image/png;base64,"));
        assert!(
            !prepared.messages[1]
                .content
                .contains("same-turn-prompt-tool-result.png")
        );
        assert!(prepared.messages[2].content.contains("Sunny, 25C"));
    }

    #[tokio::test]
    async fn prepare_messages_keeps_prompt_mode_tool_images_within_turn_under_age_limit() {
        let temp = tempfile::tempdir().unwrap();
        let user_image_path = temp.path().join("age-limit-user-attachment.png");
        let tool_image_path = temp.path().join("age-limit-tool-result.png");
        std::fs::write(&user_image_path, valid_png()).unwrap();
        std::fs::write(&tool_image_path, valid_png()).unwrap();

        let messages = vec![
            ChatMessage::user(format!(
                "Inspect the attached image, then check session information\n[IMAGE:{}]",
                user_image_path.display()
            )),
            ChatMessage::assistant(
                serde_json::json!({
                    "content": "",
                    "tool_calls": [
                        {"id": "tc_image", "name": "image_tool", "arguments": "{}"}
                    ]
                })
                .to_string(),
            ),
            ChatMessage::user(prompt_carrier(
                "<tool_result name=\"image_tool\">Generated</tool_result>",
                &[tool_image_path.display().to_string()],
            )),
            ChatMessage::assistant(
                serde_json::json!({
                    "content": "",
                    "tool_calls": [
                        {"id": "tc_session", "name": "session_info", "arguments": "{}"}
                    ]
                })
                .to_string(),
            ),
            ChatMessage::user(prompt_carrier(
                "<tool_result name=\"session_info\">session id: abc-123</tool_result>",
                &[],
            )),
        ];

        let config = MultimodalConfig {
            max_images: 4,
            max_image_turns: 1,
            ..Default::default()
        };

        let prepared = prepare_messages_for_provider(&messages, &config)
            .await
            .expect("one user turn holding two carriers must not age the turn's images out");

        assert!(
            prepared.contains_images,
            "the user's own image and the same-turn tool image must both survive the age limit"
        );

        assert!(
            prepared.messages[0]
                .content
                .contains("Inspect the attached image, then check session information")
        );
        assert!(
            prepared.messages[0]
                .content
                .contains("data:image/png;base64,")
        );
        assert!(
            !prepared.messages[0]
                .content
                .contains("age-limit-user-attachment.png")
        );
        assert!(prepared.messages[2].content.contains("[Tool results]"));
        assert!(prepared.messages[2].content.contains("Generated"));
        assert!(
            prepared.messages[2]
                .content
                .contains("data:image/png;base64,"),
            "the normalized attachment rides the carrier's marker lines"
        );
        assert!(
            !prepared.messages[2]
                .content
                .contains("age-limit-tool-result.png")
        );
        assert!(prepared.messages[4].content.contains("session id: abc-123"));
    }

    #[test]
    fn trim_images_by_age_still_strips_real_user_images_past_the_limit() {
        let messages = vec![
            ChatMessage::user("[IMAGE:/old/user-image.png]".to_string()),
            ChatMessage::assistant("Done.".to_string()),
            ChatMessage::user("Next question".to_string()),
            ChatMessage::assistant("Answered.".to_string()),
            ChatMessage::user("Follow-up".to_string()),
        ];

        let trimmed = trim_images_by_age(&messages, 1);

        assert_eq!(trimmed[0].content, "[image removed from history]");
        assert_eq!(trimmed[1].content, "Done.");
        assert_eq!(trimmed[2].content, "Next question");
        assert_eq!(trimmed[3].content, "Answered.");
        assert_eq!(trimmed[4].content, "Follow-up");
    }

    #[test]
    fn trim_images_by_age_ignores_prompt_mode_carriers_when_counting() {
        let messages = vec![
            ChatMessage::user("Inspect this screenshot.".to_string()),
            ChatMessage::assistant("On it.".to_string()),
            ChatMessage::user(prompt_carrier(
                "<tool_result name=\"image_gen\">Generated</tool_result>",
                &["/tmp/tool-image.png".to_string()],
            )),
            ChatMessage::assistant("Checked.".to_string()),
            ChatMessage::user(prompt_carrier(
                "<tool_result name=\"weather\">Sunny, 25C</tool_result>",
                &[],
            )),
        ];

        let trimmed = trim_images_by_age(&messages, 1);

        assert_eq!(trimmed[0].content, messages[0].content);
        assert_eq!(trimmed[2].content, messages[2].content);
        assert_eq!(trimmed[4].content, messages[4].content);
    }

    #[test]
    fn count_image_markers_ignores_stale_tool_results() {
        let messages = vec![
            ChatMessage::tool(native_carrier(
                "tc1",
                "Generated",
                &["/tmp/stale-tool.png".to_string()],
            )),
            ChatMessage::assistant("Done.".to_string()),
            ChatMessage::user("Next question".to_string()),
        ];

        assert_eq!(count_image_markers(&messages), 0);

        let messages = vec![
            ChatMessage::user("Create an image".to_string()),
            ChatMessage::tool(native_carrier(
                "tc1",
                "Generated",
                &["/tmp/latest-tool.png".to_string()],
            )),
        ];

        assert_eq!(count_image_markers(&messages), 1);
    }

    #[test]
    fn count_image_markers_counts_tool_images_within_turn() {
        // The image tool result sits before a later, text-only tool result in
        // the same user turn; the vision gate must still see its image.
        let messages = vec![
            ChatMessage::user("Create an image, then check the weather.".to_string()),
            ChatMessage::tool(native_carrier(
                "tc1",
                "Generated",
                &["/tmp/same-turn-tool.png".to_string()],
            )),
            ChatMessage::assistant("Checking the weather next.".to_string()),
            ChatMessage::tool(native_carrier("tc2", "Sunny, 25C", &[])),
        ];

        assert_eq!(count_image_markers(&messages), 1);
    }

    #[test]
    fn count_latest_user_image_markers_scopes_to_newest_user_message() {
        // No user messages at all -> zero.
        assert_eq!(count_latest_user_image_markers(&[]), 0);

        // The newest user message carries the image -> counted (the user just
        // sent it; the vision router surfaces a capability error).
        let just_sent = vec![
            ChatMessage::user("hi".to_string()),
            ChatMessage::assistant("hello".to_string()),
            ChatMessage::user("look at this [IMAGE:/tmp/a.png]".to_string()),
        ];
        assert_eq!(count_latest_user_image_markers(&just_sent), 1);

        // An earlier user message carried an image, but the newest user message
        // is plain text -> zero. This is the poison-prevention case: the carried
        // over marker must NOT keep re-triggering the capability error.
        let carried_over = vec![
            ChatMessage::user("look at this [IMAGE:/tmp/a.png]".to_string()),
            ChatMessage::user("what is WAL?".to_string()),
        ];
        assert_eq!(count_latest_user_image_markers(&carried_over), 0);
        // The history-wide count still sees the carried-over marker, which is
        // why the router must distinguish the two.
        assert_eq!(count_user_image_markers(&carried_over), 1);

        // A trailing tool-result carrier does not mask the real latest user
        // message (its markers are not user-sent and must not be counted here).
        let trailing_tool_result = vec![
            ChatMessage::user("inspect [IMAGE:/tmp/a.png]".to_string()),
            ChatMessage::tool(native_carrier(
                "tc1",
                "Generated",
                &["/tmp/tool.png".to_string()],
            )),
        ];
        assert_eq!(count_latest_user_image_markers(&trailing_tool_result), 1);
    }

    #[tokio::test]
    async fn resolvable_count_ignores_missing_path() {
        let messages = vec![ChatMessage::user(format!(
            "look at this [IMAGE:{}]",
            "/definitely/not/a/real/screenshot.png"
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            0
        );
    }

    #[tokio::test]
    async fn resolvable_count_accepts_existing_file() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("shot.png");
        std::fs::write(&image_path, b"not a real png; existence is all that counts").unwrap();
        let messages = vec![ChatMessage::user(format!(
            "look at this [IMAGE:{}]",
            image_path.display()
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            1
        );
    }

    #[tokio::test]
    async fn resolvable_count_accepts_structurally_valid_data_uri() {
        let uri = format!("data:image/png;base64,{CANONICAL_PNG_B64}");
        let messages = vec![ChatMessage::user(format!("inline [IMAGE:{uri}]"))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            1
        );
    }

    #[tokio::test]
    async fn resolvable_count_rejects_malformed_data_uri() {
        let uri = "data:image/png;base64,%%%";
        let messages = vec![ChatMessage::user(format!("inline [IMAGE:{uri}]"))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            0
        );
    }

    #[tokio::test]
    async fn resolvable_count_remote_follows_flag() {
        let reference = "https://example.com/cat.png";
        let messages = vec![ChatMessage::user(format!("see [IMAGE:{reference}]"))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            0
        );
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, true, Arc::new(|_: &Path| true))
                .await,
            1
        );
    }

    #[tokio::test]
    async fn resolvable_count_looks_only_at_latest_user_message() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("older.png");
        std::fs::write(&image_path, b"an older turn's real image").unwrap();
        let messages = vec![
            ChatMessage::user(format!("look [IMAGE:{}]", image_path.display())),
            ChatMessage::user("what is WAL?".to_string()),
        ];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            0
        );
    }

    #[tokio::test]
    async fn resolvable_count_skips_local_paths_the_policy_rejects() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("shot.png");
        std::fs::write(&image_path, b"not a real png; existence is all that counts").unwrap();
        let messages = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            image_path.display()
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(
                &messages,
                false,
                Arc::new(|_: &Path| false)
            )
            .await,
            0,
            "a local path the policy rejects must never count, file or no file"
        );
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            1,
            "the same message with an accepting policy counts the existing file"
        );
    }

    #[tokio::test]
    async fn resolvable_count_never_counts_relative_local_paths() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("rel.png");
        std::fs::write(
            &image_path,
            b"relative references must not resolve against the process cwd",
        )
        .unwrap();
        let messages = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            "rel.png"
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            0,
            "a relative reference never counts, even when the predicate accepts everything"
        );
        // Contrast: the same file reached by its absolute path does count, so
        // the zero above comes from relativity, not from a missing file.
        let absolute = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            image_path.display()
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&absolute, false, Arc::new(|_: &Path| true))
                .await,
            1
        );
    }

    #[tokio::test]
    async fn resolvable_count_does_not_probe_rejected_paths() {
        let probed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probed_for_predicate = std::sync::Arc::clone(&probed);
        let path_allowed: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
            Arc::new(move |_: &Path| -> bool {
                probed_for_predicate.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            });
        // Both local markers name files that are never created: a rejected
        // path must count 0 without the file ever needing to exist. They sit
        // under a temp dir so they are absolute on every platform; a rooted
        // path such as `/definitely/...` has no drive on Windows and would be
        // refused as relative before the predicate ran.
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("left.png");
        let right = temp.path().join("right.png");
        let messages = vec![ChatMessage::user(format!(
            "compare [IMAGE: {}] with [IMAGE: {}]",
            left.display(),
            right.display()
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, path_allowed.clone())
                .await,
            0
        );
        assert_eq!(
            probed.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the predicate runs exactly once per local marker"
        );
        // A structurally valid data URI in the same message resolves without
        // the predicate being consulted for it.
        let data_uri = format!("data:image/png;base64,{CANONICAL_PNG_B64}");
        let with_data_uri = vec![ChatMessage::user(format!(
            "compare [IMAGE: {}] with [IMAGE: {}]",
            data_uri,
            right.display()
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&with_data_uri, false, path_allowed).await,
            1
        );
        assert_eq!(
            probed.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "only the local markers consulted the predicate; the data URI did not"
        );
    }

    #[tokio::test]
    async fn resolvable_count_stops_all_work_after_candidate_budget() {
        let probed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probed_for_predicate = std::sync::Arc::clone(&probed);
        let path_allowed: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
            Arc::new(move |_: &Path| -> bool {
                probed_for_predicate.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            });
        let temp = tempfile::tempdir().unwrap();
        // 20 accepted absolute markers, all naming missing files. Only the
        // first MAX_RESOLVABILITY_CANDIDATES get any work (predicate plus
        // probe, all missing); the rest count as resolvable with no policy
        // call and no probe. The returned count is exactly the overflow
        // remainder, which pins the bound at 16: a bound of 15 would give
        // count 5 and predicate calls 15; a bound of 17 gives 3 and 17.
        let markers: Vec<String> = (0..20)
            .map(|i| {
                format!(
                    "[IMAGE: {}]",
                    temp.path().join(format!("missing-{i}.png")).display()
                )
            })
            .collect();
        let messages = vec![ChatMessage::user(format!(
            "look at these {}",
            markers.join(" ")
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, path_allowed).await,
            20 - MAX_RESOLVABILITY_CANDIDATES,
            "markers beyond the candidate bound count as resolvable with no work at all"
        );
        assert_eq!(
            probed.load(std::sync::atomic::Ordering::SeqCst),
            MAX_RESOLVABILITY_CANDIDATES,
            "the predicate runs only for candidates; overflow markers get no policy call"
        );
    }

    #[tokio::test]
    async fn resolvable_count_probes_all_markers_at_or_below_budget() {
        let temp = tempfile::tempdir().unwrap();
        // 16 accepted absolute markers, all missing: every one is probed, so
        // none counts as resolvable. If the last marker had been
        // short-circuited by the budget, the count would be 1.
        let markers: Vec<String> = (0..MAX_RESOLVABILITY_CANDIDATES)
            .map(|i| {
                format!(
                    "[IMAGE: {}]",
                    temp.path().join(format!("missing-{i}.png")).display()
                )
            })
            .collect();
        let messages = vec![ChatMessage::user(format!(
            "look at these {}",
            markers.join(" ")
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, Arc::new(|_: &Path| true))
                .await,
            0,
            "at or below the budget every accepted marker is probed, so missing files count 0"
        );
    }

    /// The gate's policy-resolution and existence work must run OFF the
    /// async executor. The predicate below signals "entered" and then
    /// blocks on a "release" channel; the `tokio::spawn`ed watcher task
    /// can only observe "entered" and send the release if the runtime's
    /// single thread is free, which is only true when the predicate runs
    /// inside `spawn_blocking` rather than on the executor thread. If the
    /// predicate ever moves back onto the executor thread, it blocks the
    /// only runtime thread in `recv_timeout`, the watcher never runs, the
    /// flag stays false, and this test fails within the 5 s timeout
    /// instead of hanging. Do NOT "simplify" this onto a multi_thread
    /// runtime: a second worker thread would schedule the watcher even
    /// with the predicate inline on an executor thread, and the test
    /// would silently stop proving anything.
    #[tokio::test]
    async fn resolvable_count_runs_predicate_and_probe_off_the_executor() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("shot.png");
        std::fs::write(&image_path, b"existence is all that counts").unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        // Neither mpsc end is `Sync`, and the predicate must be; the
        // mutexes make the captured sender and receiver shareable without
        // changing the handshake (the predicate blocks in `recv_timeout`
        // inside its mutex while the watcher holds no lock).
        let entered_tx = std::sync::Mutex::new(entered_tx);
        let release_rx = std::sync::Mutex::new(release_rx);
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let released_for_predicate = std::sync::Arc::clone(&released);
        let path_allowed: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
            Arc::new(move |_: &Path| -> bool {
                entered_tx
                    .lock()
                    .expect("entered sender lockable")
                    .send(())
                    .expect("entered signal sendable");
                let arrived = release_rx
                    .lock()
                    .expect("release receiver lockable")
                    .recv_timeout(std::time::Duration::from_secs(5));
                released_for_predicate.store(arrived.is_ok(), std::sync::atomic::Ordering::SeqCst);
                true
            });
        // The watcher runs detached on the runtime's own thread pool via
        // the sanctioned spawn wrapper (plain `tokio::spawn` is
        // workspace-disallowed); its handle is intentionally dropped.
        let _watcher = zeroclaw_spawn::spawn!(async move {
            loop {
                if entered_rx.try_recv().is_ok() {
                    release_tx.send(()).expect("release signal sendable");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let messages = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            image_path.display()
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, path_allowed).await,
            1,
            "the existing file resolves through the blocking task"
        );
        assert!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            "the runtime-thread watcher observed the predicate and released it, \
             so the predicate ran off the executor thread"
        );
    }

    /// Fail toward refusal when the blocking task dies: a predicate that
    /// panics surfaces as a `JoinError`, and every candidate must then
    /// count as resolvable so the caller errors loudly instead of
    /// silently degrading. The panic unwinds on the blocking thread and
    /// is caught by `spawn_blocking`; test profiles keep unwinding
    /// (`panic = "abort"` is release-only), so the process does not
    /// abort. The panic message may appear in captured test output; that
    /// noise is expected.
    #[tokio::test]
    async fn resolvable_count_counts_all_candidates_resolvable_when_blocking_task_panics() {
        let temp = tempfile::tempdir().unwrap();
        let path_allowed: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
            Arc::new(|_: &Path| -> bool { panic!("predicate died") });
        let markers: Vec<String> = (0..3)
            .map(|i| {
                format!(
                    "[IMAGE: {}]",
                    temp.path().join(format!("missing-{i}.png")).display()
                )
            })
            .collect();
        let messages = vec![ChatMessage::user(format!(
            "look at these {}",
            markers.join(" ")
        ))];
        assert_eq!(
            count_latest_user_resolvable_image_markers(&messages, false, path_allowed).await,
            3,
            "a dead blocking task counts every candidate as resolvable, failing toward refusal"
        );
    }

    #[tokio::test]
    async fn prepare_messages_trims_excess_images_from_older_messages() {
        // 3 messages, each with 1 image — max is 2.
        // Past the cap the count drops to the low-water mark of 1, so the two
        // oldest images are stripped.
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/old.png]\nOld caption".to_string()),
            ChatMessage::user("[IMAGE:/tmp/mid.png]\nMid caption".to_string()),
            ChatMessage::user("[IMAGE:/tmp/new.png]\nNew caption".to_string()),
        ];

        // Should not error — instead trims oldest. (Will error on
        // normalize_image_reference for the surviving image since
        // /tmp/new.png doesn't exist, but the trimming itself should
        // succeed.)
        let trimmed = trim_old_images(&messages, 2);
        assert_eq!(trimmed.len(), 3);

        // Oldest message should have image stripped
        let (_, refs0) = parse_image_markers(&trimmed[0].content);
        assert!(refs0.is_empty(), "oldest image should be stripped");
        assert!(trimmed[0].content.contains("Old caption"));

        // The middle image goes in the same batch; only the newest survives.
        let (_, refs1) = parse_image_markers(&trimmed[1].content);
        assert!(refs1.is_empty(), "middle image should be stripped");
        assert!(trimmed[1].content.contains("Mid caption"));
        let (_, refs2) = parse_image_markers(&trimmed[2].content);
        assert_eq!(refs2.len(), 1);
    }

    #[test]
    fn trim_old_images_replaces_image_only_message() {
        // A message with only an image and no text should get a placeholder.
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/old.png]".to_string()),
            ChatMessage::user("[IMAGE:/tmp/new.png]\nKeep this".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 1);
        assert_eq!(trimmed[0].content, "[image removed from history]");
        assert!(trimmed[1].content.contains("[IMAGE:/tmp/new.png]"));
    }

    #[test]
    fn trim_old_images_partially_trims_a_multi_image_message() {
        // A single message has 3 images and the budget is 1, so exactly 2 must
        // be dropped. Evicting the message as a unit would remove all three and
        // leave zero images, spending none of the budget the operator allowed.
        let messages = vec![
            ChatMessage::user(
                "[IMAGE:/tmp/a.png]\n[IMAGE:/tmp/b.png]\n[IMAGE:/tmp/c.png]\nThree pics"
                    .to_string(),
            ),
            ChatMessage::user("Just text, no images".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 1);
        assert_eq!(trimmed.len(), 2);
        // The newest image in the message survives; the two older ones go.
        let (_, refs0) = parse_image_markers(&trimmed[0].content);
        assert_eq!(refs0, vec!["/tmp/c.png".to_string()]);
        assert!(trimmed[0].content.contains("Three pics"));
        // Second message unchanged
        assert_eq!(trimmed[1].content, "Just text, no images");
    }

    #[test]
    fn images_kept_under_cap_evicts_in_batches_down_to_the_low_water_mark() {
        // Under or at the cap nothing is evicted.
        for total in 0..=4 {
            assert_eq!(images_kept_under_cap(total, 4), total);
        }
        // Past a cap of 4 the count drops to 2, climbs back to 4, and drops
        // again: one eviction per three new images.
        let kept: Vec<usize> = (5..=11).map(|t| images_kept_under_cap(t, 4)).collect();
        assert_eq!(kept, vec![2, 3, 4, 2, 3, 4, 2]);
        // A cap of 1 has no room for a batch: every new image evicts one.
        for total in 1..=6 {
            assert_eq!(images_kept_under_cap(total, 1), 1);
        }
        // The largest cap the config allows: 17 -> 8, back up to 16 at 25.
        assert_eq!(images_kept_under_cap(17, 16), 8);
        assert_eq!(images_kept_under_cap(25, 16), 16);
        assert_eq!(images_kept_under_cap(26, 16), 8);
        // Odd caps round the mark up: 3 -> 2, 5 -> 3.
        assert_eq!(images_kept_under_cap(4, 3), 2);
        assert_eq!(images_kept_under_cap(6, 5), 3);
    }

    #[test]
    fn trim_old_images_keeps_exactly_the_low_water_count() {
        // Whatever the per-message distribution, the survivors equal
        // `images_kept_under_cap`: the trim neither overshoots nor undershoots
        // the batch rule.
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/a.png]\n[IMAGE:/tmp/b.png]\nPair".to_string()),
            ChatMessage::user("[IMAGE:/tmp/c.png]\nSingle".to_string()),
            ChatMessage::user("[IMAGE:/tmp/d.png]\n[IMAGE:/tmp/e.png]\nAnother pair".to_string()),
        ];

        for (max_images, expected) in [(1, 1), (2, 1), (3, 3), (4, 2), (5, 5)] {
            let trimmed = trim_old_images(&messages, max_images);
            assert_eq!(
                count_image_markers(&trimmed),
                expected,
                "max_images={max_images} over five images must keep {expected}"
            );
        }
    }

    #[test]
    fn trim_old_images_keeps_the_newest_images_across_messages() {
        // Four images against a cap of 3 drop to the mark of 2: the two oldest
        // go, one of them partway through the first message.
        let messages = vec![
            ChatMessage::user(
                "[IMAGE:/tmp/a.png]\n[IMAGE:/tmp/b.png]\n[IMAGE:/tmp/c.png]\nOld".to_string(),
            ),
            ChatMessage::user("[IMAGE:/tmp/d.png]\nNew".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 3);

        let (_, refs0) = parse_image_markers(&trimmed[0].content);
        assert_eq!(refs0, vec!["/tmp/c.png".to_string()]);
        let (_, refs1) = parse_image_markers(&trimmed[1].content);
        assert_eq!(refs1, vec!["/tmp/d.png".to_string()]);
    }

    #[test]
    fn trim_old_images_skips_assistant_messages() {
        // Assistant messages with image markers should not be counted or stripped.
        let messages = vec![
            ChatMessage::assistant("[IMAGE:/tmp/assistant.png]\nAssistant generated".to_string()),
            ChatMessage::user("[IMAGE:/tmp/user1.png]\nFirst".to_string()),
            ChatMessage::user("[IMAGE:/tmp/user2.png]\nSecond".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 1);
        // Assistant message untouched (not counted toward limit)
        assert!(trimmed[0].content.contains("[IMAGE:/tmp/assistant.png]"));
        // Oldest user image stripped
        let (_, refs1) = parse_image_markers(&trimmed[1].content);
        assert!(refs1.is_empty());
        assert!(trimmed[1].content.contains("First"));
        // Newest user image kept
        let (_, refs2) = parse_image_markers(&trimmed[2].content);
        assert_eq!(refs2.len(), 1);
    }

    #[test]
    fn trim_old_images_counts_latest_tool_messages() {
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/user-old.png]\nOldest".to_string()),
            ChatMessage::tool(native_carrier(
                "tc1",
                "Generated",
                &["/tmp/tool-new.png".to_string()],
            )),
        ];

        let trimmed = trim_old_images(&messages, 1);
        let (_, refs0) = parse_image_markers(&trimmed[0].content);
        assert!(refs0.is_empty(), "oldest user image should be stripped");
        assert!(trimmed[0].content.contains("Oldest"));

        assert_eq!(
            carrier_image_targets(&trimmed[1].content),
            vec!["/tmp/tool-new.png".to_string()],
            "the newest image, on a carrier, survives the cap"
        );
        let parsed =
            zeroclaw_api::tool_carrier::parse_native_tool_carrier(&trimmed[1].content).unwrap();
        assert_eq!(parsed.text, "Generated", "the carrier body is untouched");
    }

    #[test]
    fn trim_old_images_no_trimming_when_under_limit() {
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/a.png]\nCaption A".to_string()),
            ChatMessage::user("[IMAGE:/tmp/b.png]\nCaption B".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 5);
        // Nothing should change — both images are under the limit
        assert_eq!(trimmed[0].content, messages[0].content);
        assert_eq!(trimmed[1].content, messages[1].content);
    }

    #[test]
    fn trim_old_images_no_trimming_when_exactly_at_limit() {
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/a.png]\nA".to_string()),
            ChatMessage::user("[IMAGE:/tmp/b.png]\nB".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 2);
        assert_eq!(trimmed[0].content, messages[0].content);
        assert_eq!(trimmed[1].content, messages[1].content);
    }

    #[test]
    fn trim_old_images_empty_messages() {
        let trimmed = trim_old_images(&[], 4);
        assert!(trimmed.is_empty());
    }

    #[test]
    fn trim_old_images_interleaved_roles() {
        // Realistic conversation: user sends image, assistant replies, user sends
        // another image, etc. Only user messages should be candidates for trimming.
        let messages = vec![
            ChatMessage::user("[IMAGE:/tmp/1.png]\nLook at this".to_string()),
            ChatMessage::assistant("I see a photo.".to_string()),
            ChatMessage::user("[IMAGE:/tmp/2.png]\nWhat about this?".to_string()),
            ChatMessage::assistant("That's a chart.".to_string()),
            ChatMessage::user("[IMAGE:/tmp/3.png]\nAnd this one".to_string()),
        ];

        let trimmed = trim_old_images(&messages, 2);
        assert_eq!(trimmed.len(), 5);
        // Three images against a cap of 2 drop to the mark of 1: both older
        // user images stripped, their text kept.
        let (_, refs0) = parse_image_markers(&trimmed[0].content);
        assert!(refs0.is_empty());
        assert!(trimmed[0].content.contains("Look at this"));
        let (_, refs2) = parse_image_markers(&trimmed[2].content);
        assert!(refs2.is_empty());
        assert!(trimmed[2].content.contains("What about this?"));
        // Assistant messages untouched
        assert_eq!(trimmed[1].content, "I see a photo.");
        assert_eq!(trimmed[3].content, "That's a chart.");
        // Newest user image kept
        let (_, refs4) = parse_image_markers(&trimmed[4].content);
        assert_eq!(refs4.len(), 1);
    }

    #[test]
    fn trim_old_images_strips_multiple_oldest_messages() {
        // 5 user images, max 1 — should strip the first 4 messages' images.
        let messages: Vec<ChatMessage> = (1..=5)
            .map(|i| ChatMessage::user(format!("[IMAGE:/tmp/{i}.png]\nCaption {i}")))
            .collect();

        let trimmed = trim_old_images(&messages, 1);
        assert_eq!(trimmed.len(), 5);
        for (i, msg) in trimmed.iter().enumerate().take(4) {
            let (_, refs) = parse_image_markers(&msg.content);
            assert!(refs.is_empty(), "message {i} should have images stripped");
            assert!(msg.content.contains(&format!("Caption {}", i + 1)));
        }
        // Only the last message keeps its image
        let (_, refs_last) = parse_image_markers(&trimmed[4].content);
        assert_eq!(refs_last.len(), 1);
    }

    #[tokio::test]
    async fn prepare_messages_trims_then_normalizes_surviving_images() {
        // End-to-end: 3 images, max 2. The cap drops to the low-water mark of
        // 1, and the surviving newest image is normalized (base64-encoded).
        let temp = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for name in ["old.png", "mid.png", "new.png"] {
            let p = temp.path().join(name);
            std::fs::write(&p, valid_png()).unwrap();
            paths.push(p);
        }

        let messages = vec![
            ChatMessage::user(format!("[IMAGE:{}]\nOld", paths[0].display())),
            ChatMessage::user(format!("[IMAGE:{}]\nMid", paths[1].display())),
            ChatMessage::user(format!("[IMAGE:{}]\nNew", paths[2].display())),
        ];

        let config = MultimodalConfig {
            max_images: 2,
            max_image_size_mb: 5,
            allow_remote_fetch: false,
            ..Default::default()
        };

        let result = prepare_messages_for_provider(&messages, &config)
            .await
            .expect("should succeed after trimming");

        assert!(result.contains_images);
        assert_eq!(result.messages.len(), 3);
        // First message should have image stripped, text preserved
        assert!(!result.messages[0].content.contains("data:image"));
        assert!(result.messages[0].content.contains("Old"));
        // Second goes in the same batch; only the third is base64-encoded
        assert!(!result.messages[1].content.contains("data:image"));
        assert!(result.messages[1].content.contains("Mid"));
        assert!(result.messages[2].content.contains("data:image"));
    }

    #[tokio::test]
    async fn prepare_messages_caps_to_newest_successful_images() {
        let temp = tempfile::tempdir().unwrap();
        let png_data = valid_png();

        // Nine distinct valid image files across nine user messages, max 4.
        let mut messages = Vec::new();
        for i in 0..9 {
            let p = temp.path().join(format!("img{i}.png"));
            std::fs::write(&p, &png_data).unwrap();
            messages.push(ChatMessage::user(format!(
                "[IMAGE:{}]\nImage {i}",
                p.display()
            )));
        }

        let config = MultimodalConfig {
            max_images: 4,
            max_image_size_mb: 5,
            allow_remote_fetch: false,
            max_image_turns: 0, // disable age-based trimming to isolate the cap
            ..Default::default()
        };

        let result = prepare_messages_for_provider(&messages, &config)
            .await
            .expect("should succeed");

        // Nine images against a cap of 4: the batch rule keeps
        // 2 + (9 - 5) % 3 = 3.
        let surviving = result
            .messages
            .iter()
            .filter(|m| m.content.contains("data:image"))
            .count();
        assert_eq!(surviving, 3, "output should keep the batch-rule count");
        assert_eq!(
            result.submitted_image_ids,
            provider_image_ids(&result.messages)
        );
        assert_eq!(result.submitted_image_ids.len(), 3);
        assert_eq!(
            result.newest_user_image_ids,
            provider_image_ids_in_message(&result.messages[8])
        );

        // ...and it is the newest three that survive; the oldest six are stripped.
        for (i, m) in result.messages.iter().enumerate() {
            if i < 6 {
                assert!(
                    !m.content.contains("data:image"),
                    "oldest message {i} should be capped out"
                );
                assert!(m.content.contains(&format!("Image {i}")));
            } else {
                assert!(
                    m.content.contains("data:image"),
                    "newest message {i} should survive the cap"
                );
            }
        }
    }

    /// Past the cap, a new image evicts down to the low-water mark in one
    /// bounded mutation of the oldest image-bearing messages; an image-free
    /// follow-up produces a byte-identical provider view; the next two new
    /// images change no earlier message; the one after that evicts the next
    /// batch. With `max_images = 4` that is one cache rewrite per three new
    /// images. This pins the deterministic eviction the cap events report, for
    /// persistent user images with age trimming disabled and no tool-result
    /// images. Outside that scope, a current-turn tool image going stale
    /// lowers the count on the next turn and can restore an evicted user
    /// image, and `max_image_turns` can age out an image on an image-free
    /// turn.
    #[tokio::test]
    async fn image_cap_eviction_is_bounded_and_prefix_stable() {
        let temp = tempfile::tempdir().unwrap();
        let png_data = valid_png();
        let config = MultimodalConfig {
            max_images: 4,
            max_image_size_mb: 5,
            allow_remote_fetch: false,
            max_image_turns: 0,
            ..Default::default()
        };
        let img = |i: usize| {
            let p = temp.path().join(format!("img{i}.png"));
            std::fs::write(&p, &png_data).unwrap();
            p
        };
        // Four image turns (one image-only, three with captions), each answered.
        let mut history = vec![ChatMessage::system("sys")];
        for i in 0..4 {
            let p = img(i);
            let content = if i == 1 {
                format!("[IMAGE:{}]", p.display())
            } else {
                format!("[IMAGE:{}]\ncaption {i}", p.display())
            };
            history.push(ChatMessage::user(content));
            history.push(ChatMessage::assistant(format!("saw {i}")));
        }
        let p0 = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        // Fifth image arrives: the count drops to the mark of two in one
        // mutation of the three oldest image messages. Captioned ones keep
        // their caption; the image-only one becomes the removal placeholder.
        history.push(ChatMessage::user(format!(
            "[IMAGE:{}]\ncaption 4",
            img(4).display()
        )));
        let p1 = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        // The fixtures must decode: a rejected image would still be trimmed by
        // marker count but never reach the provider, and the contract below
        // would pass without a single image block in play.
        let inlined = |p: &PreparedMessages| {
            p.messages
                .iter()
                .filter(|m| m.content.contains("data:image"))
                .count()
        };
        assert_eq!(inlined(&p0), 4, "all four fixtures inline before the cap");
        assert_eq!(inlined(&p1), 2, "the cap evicts down to the mark of two");
        let changed1: Vec<usize> = p0
            .messages
            .iter()
            .zip(p1.messages.iter())
            .enumerate()
            .filter(|(_, (x, y))| x.content != y.content)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            changed1,
            vec![1, 3, 5],
            "fifth image mutates only the three oldest image messages"
        );
        assert!(p1.messages[1].content.contains("caption 0"));
        assert!(!p1.messages[1].content.contains("data:image"));
        assert_eq!(p1.messages[3].content, "[image removed from history]");
        assert!(p1.messages[5].content.contains("caption 2"));
        assert!(!p1.messages[5].content.contains("data:image"));

        // Following image-free request: the provider view is byte-stable.
        history.push(ChatMessage::assistant("saw 4"));
        history.push(ChatMessage::user("no image this time"));
        let p2 = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        let prefix_equal = p1
            .messages
            .iter()
            .zip(p2.messages.iter())
            .all(|(x, y)| x.role == y.role && x.content == y.content);
        assert!(prefix_equal, "image-free follow-up must be byte-stable");

        // Sixth and seventh images fit under the cap again: neither changes
        // an earlier message.
        history.push(ChatMessage::assistant("ok"));
        history.push(ChatMessage::user(format!(
            "[IMAGE:{}]\ncaption 5",
            img(5).display()
        )));
        let p3 = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        assert_eq!(inlined(&p3), 3);
        assert_eq!(
            trimmed_span(&p2.messages, &p3.messages),
            None,
            "sixth image changes no earlier message"
        );
        history.push(ChatMessage::assistant("saw 5"));
        history.push(ChatMessage::user(format!(
            "[IMAGE:{}]\ncaption 6",
            img(6).display()
        )));
        let p4 = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        assert_eq!(inlined(&p4), 4);
        assert_eq!(
            trimmed_span(&p3.messages, &p4.messages),
            None,
            "seventh image changes no earlier message"
        );

        // Eighth image takes the count past the cap again: the next batch,
        // images 3, 4 and 5, is evicted in one mutation.
        history.push(ChatMessage::assistant("saw 6"));
        history.push(ChatMessage::user(format!(
            "[IMAGE:{}]\ncaption 7",
            img(7).display()
        )));
        let p5 = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        assert_eq!(inlined(&p5), 2);
        assert_eq!(
            trimmed_span(&p4.messages, &p5.messages),
            Some((7, 13)),
            "eighth image evicts the next batch, from image 3 to image 5"
        );
    }

    #[tokio::test]
    async fn image_cap_eviction_event_names_the_rewritten_message() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // A failing assertion must not skip the hook cleanup, so the clear
        // lives in a drop guard rather than a trailing call.
        struct HookCleanup;
        impl Drop for HookCleanup {
            fn drop(&mut self) {
                zeroclaw_log::clear_broadcast_hook();
            }
        }
        let _cleanup = HookCleanup;

        let temp = tempfile::tempdir().unwrap();
        let png_data = valid_png();
        let img = |i: usize| {
            let p = temp.path().join(format!("img{i}.png"));
            std::fs::write(&p, &png_data).unwrap();
            p
        };
        // One image-only turn (i == 1), captioned turns otherwise, each
        // answered; the image-only message becomes the removal placeholder
        // once its image is evicted.
        let history_with = |turns: usize| {
            let mut history = vec![ChatMessage::system("sys")];
            for i in 0..turns {
                let content = if i == 1 {
                    format!("[IMAGE:{}]", img(i).display())
                } else {
                    format!("[IMAGE:{}]\ncaption {i}", img(i).display())
                };
                history.push(ChatMessage::user(content));
                history.push(ChatMessage::assistant(format!("saw {i}")));
            }
            history
        };

        // Scenario 1: four images against `max_images: 3`. The
        // (`max_images`, `images_before_cap`) pair (3, 4) is
        // unique to this invocation among the crate's tests, so another
        // test's frame can never be selected here.
        let config = MultimodalConfig {
            max_images: 3,
            max_image_size_mb: 5,
            allow_remote_fetch: false,
            max_image_turns: 0,
            ..Default::default()
        };
        let history = history_with(4);
        let _ = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        // Other tests in this process emit into the same channel; select on
        // the message text plus both values, never just the first frame.
        let mut found = None;
        while let Ok(value) = rx.try_recv() {
            let attrs = &value["attributes"];
            if value["message"]
                .as_str()
                .is_some_and(|m| m.contains("image cap exceeded"))
                && value["severity_text"] == "WARN"
                && attrs["max_images"] == 3
                && attrs["images_before_cap"] == 4
            {
                found = Some(value);
                break;
            }
        }
        let frame = found.expect("cap WARN frame with max_images 3 and images_before_cap 4");
        // Four images against a cap of 3 drop to the mark of 2: the two oldest
        // image messages are rewritten.
        assert_eq!(frame["attributes"]["first_trimmed_index"], 1);
        assert_eq!(frame["attributes"]["last_trimmed_index"], 3);
        assert_eq!(frame["attributes"]["images_evicted"], 2);

        // Scenario 2: five images against `max_images: 2` evicts several
        // images in one trim; the pair (2, 5) is likewise unique to this
        // invocation.
        let config = MultimodalConfig {
            max_images: 2,
            max_image_size_mb: 5,
            allow_remote_fetch: false,
            max_image_turns: 0,
            ..Default::default()
        };
        let history = history_with(5);
        let _ = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        let mut found = None;
        while let Ok(value) = rx.try_recv() {
            let attrs = &value["attributes"];
            if value["message"]
                .as_str()
                .is_some_and(|m| m.contains("image cap exceeded"))
                && value["severity_text"] == "WARN"
                && attrs["max_images"] == 2
                && attrs["images_before_cap"] == 5
            {
                found = Some(value);
                break;
            }
        }
        let frame = found.expect("cap WARN frame with max_images 2 and images_before_cap 5");
        // The span covers every message the trim rewrote: first is the
        // oldest image message, last the newest evicted one. Five images
        // against a cap of 2 keep 1 + (5 - 3) % 2 = 1, so four go.
        assert_eq!(frame["attributes"]["first_trimmed_index"], 1);
        assert_eq!(frame["attributes"]["last_trimmed_index"], 7);
        assert_eq!(frame["attributes"]["images_evicted"], 4);
    }

    #[tokio::test]
    async fn prepare_messages_skips_remote_url_when_disabled() {
        let messages = vec![ChatMessage::user(
            "Look [IMAGE:https://example.com/img.png]".to_string(),
        )];

        let result = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("disabled remote image should be skipped");

        assert!(!result.contains_images);
        assert_eq!(result.messages.len(), 1);
        assert!(result.messages[0].content.contains("Look"));
        assert!(
            result.messages[0]
                .content
                .contains("1 attached image(s) could not be loaded")
        );
        assert!(
            !result.messages[0]
                .content
                .contains("https://example.com/img.png")
        );
    }

    #[tokio::test]
    async fn prepare_messages_skips_oversized_local_image() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("big.png");

        let bytes = vec![0u8; 1024 * 1024 + 1];
        std::fs::write(&image_path, bytes).unwrap();

        let messages = vec![ChatMessage::user(format!(
            "[IMAGE:{}]",
            image_path.display()
        ))];
        let config = MultimodalConfig {
            max_images: 4,
            max_image_size_mb: 1,
            allow_remote_fetch: false,
            ..Default::default()
        };

        let result = prepare_messages_for_provider(&messages, &config)
            .await
            .expect("oversized local image should be skipped");

        assert!(!result.contains_images);
        assert_eq!(result.messages.len(), 1);
        assert!(
            result.messages[0]
                .content
                .contains("1 attached image(s) could not be loaded")
        );
        assert!(
            !result.messages[0]
                .content
                .contains(image_path.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn prepare_messages_keeps_successful_images_when_some_are_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("ok.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let messages = vec![ChatMessage::user(format!(
            "Look [IMAGE:{}] and [IMAGE:https://example.com/missing.png]",
            image_path.display()
        ))];

        let result = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .expect("valid local image should survive while remote image is skipped");

        assert!(result.contains_images);
        assert!(
            result.messages[0]
                .content
                .contains("data:image/png;base64,")
        );
        assert!(
            result.messages[0]
                .content
                .contains("1 of 2 attached image(s) could not be loaded")
        );
        assert!(
            !result.messages[0]
                .content
                .contains("https://example.com/missing.png")
        );
    }

    #[tokio::test]
    async fn failed_images_consume_budget_under_pre_normalization_trim() {
        // BEHAVIOR CHANGE: the per-request image cap is now applied
        // *before* normalization, so a newer image that fails to load does
        // consume budget and can evict an older valid one.
        //
        // Rationale: full pixel validation is CPU/memory intensive, unlike the
        // prior header-only sniff. Normalizing every candidate in a long
        // history before capping created an unbounded resource sink — a
        // history of N images forced N full decodes even though only
        // `max_images` are ever sent. Bounding decode work takes precedence
        // over preserving an older image when a newer reference is broken.
        //
        // The aggregate decode budget (`AGGREGATE_DECODE_BUDGET_BYTES`)
        // provides the second bound for images that survive the cap.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("older-valid.png");
        std::fs::write(&image_path, valid_png()).unwrap();

        let messages = vec![
            ChatMessage::user(format!(
                "Older valid image [IMAGE:{}]",
                image_path.display()
            )),
            ChatMessage::user(
                "Newer broken image [IMAGE:https://example.com/missing.png]".to_string(),
            ),
        ];
        let config = MultimodalConfig {
            max_images: 1,
            max_image_size_mb: 5,
            allow_remote_fetch: false,
            ..Default::default()
        };

        let result = prepare_messages_for_provider(&messages, &config)
            .await
            .expect("a broken newer image must not fail the whole turn");

        // The cap kept only the newest marker, which then failed to load, so
        // no image survives — but the turn still succeeds and the model is
        // told what happened.
        assert!(
            !result.contains_images,
            "newest marker failed to load, so no image should be inlined: {:?}",
            result.messages
        );
        assert!(result.submitted_image_ids.is_empty());
        assert!(result.newest_user_image_ids.is_empty());
        assert!(
            result.messages[0].content.contains("Older valid image"),
            "older message text must survive the cap"
        );
        assert!(
            !result.messages[0]
                .content
                .contains("data:image/png;base64,"),
            "older image was capped out before normalization"
        );
        assert!(result.messages[1].content.contains("Newer broken image"));
        assert!(
            result.messages[1]
                .content
                .contains("1 attached image(s) could not be loaded")
        );
        assert!(
            !result.messages[1]
                .content
                .contains("https://example.com/missing.png"),
            "raw URL must not leak to the model"
        );
    }

    #[test]
    fn extract_ollama_image_payload_supports_data_uris() {
        let payload = extract_ollama_image_payload("data:image/png;base64,abcd==")
            .expect("payload should be extracted");
        assert_eq!(payload, "abcd==");
    }

    #[test]
    fn parse_image_markers_strips_markers_leaving_caption() {
        let input = "[IMAGE:/tmp/photo.jpg]\n\nDescribe this screenshot";
        let (cleaned, refs) = parse_image_markers(input);
        assert_eq!(cleaned, "Describe this screenshot");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0], "/tmp/photo.jpg");
    }

    #[test]
    fn parse_image_markers_image_only_message_becomes_empty() {
        let input = "[IMAGE:/tmp/photo.jpg]";
        let (cleaned, refs) = parse_image_markers(input);
        assert!(
            cleaned.is_empty(),
            "expected empty string, got: {cleaned:?}"
        );
        assert_eq!(refs.len(), 1);
    }
    #[test]
    fn provider_image_filter_removes_only_selected_identity() {
        let first = "data:image/png;base64,AAAA";
        let second = "data:image/png;base64,BBBB";
        let messages = vec![ChatMessage::user(format!(
            "compare [IMAGE:{first}] with [IMAGE:{second}]"
        ))];
        let ids = provider_image_ids(&messages);

        let filtered = omit_provider_image_ids(&messages, &ids[1..]);

        assert_eq!(provider_image_ids(&filtered), vec![ids[0]]);
        assert!(filtered[0].content.contains(first));
        assert!(!filtered[0].content.contains(second));
        assert!(filtered[0].content.contains("compare"));
    }

    #[test]
    fn provider_image_filter_preserves_literal_roles_and_tool_arguments() {
        let marker = "[IMAGE:data:image/png;base64,AAAA]";
        let assistant = serde_json::json!({
            "reasoning_content": format!("signed literal {marker}"),
            "signature": "signed-reasoning",
            "tool_calls": [{"function": {"arguments": format!("{{\"literal\":\"{marker}\"}}")}}],
        })
        .to_string();
        let old_tool = serde_json::json!({"content": format!("old {marker}")}).to_string();
        let current_tool = serde_json::json!({
            "tool_call_id": "call-1",
            "content": format!("new {marker}"),
            "attachments": [{"kind": "image", "target": "data:image/png;base64,AAAA"}],
        })
        .to_string();
        let messages = vec![
            ChatMessage::system(format!("system literal {marker}")),
            ChatMessage::user("first turn"),
            ChatMessage::tool(old_tool),
            ChatMessage::user(format!("inspect {marker}")),
            ChatMessage::assistant(assistant),
            ChatMessage::tool(current_tool),
        ];
        let omitted = provider_image_ids(&[ChatMessage::user(marker)]);

        let filtered = omit_provider_image_ids(&messages, &omitted);

        assert_eq!(filtered[0].content, messages[0].content);
        assert_eq!(filtered[2].content, messages[2].content);
        assert_eq!(filtered[4].content, messages[4].content);
        assert!(!filtered[3].content.contains(marker));
        let tool: serde_json::Value = serde_json::from_str(&filtered[5].content).unwrap();
        assert_eq!(tool["tool_call_id"], "call-1");
        assert_eq!(tool["content"], format!("new {marker}"));
        assert_eq!(tool["attachments"], serde_json::json!([]));
        assert!(provider_image_ids(&filtered).is_empty());
    }

    #[test]
    fn provider_image_filter_preserves_carrier_bodies_and_other_attachments() {
        let first = "data:image/png;base64,AAAA";
        let second = "data:image/png;base64,BBBB";
        let body = format!("quoted [IMAGE:{first}] and [IMAGE:{second}]\n  keep indentation\n");
        let audio = AttachmentReference {
            kind: AttachmentKind::Audio,
            target: "/tmp/clip.wav".to_string(),
        };
        let attachments = vec![image_marker(first), image_marker(second), audio.clone()];
        let native = serde_json::json!({
            "tool_call_id": "call-1",
            "content": body,
            "attachments": zeroclaw_api::tool_carrier::render_native_attachments(&attachments),
            "data": null,
            "extra": {"preserve": true},
        })
        .to_string();
        let messages = vec![
            ChatMessage::user("inspect"),
            ChatMessage::tool(native),
            ChatMessage::user(render_prompt_tool_carrier(&body, &attachments)),
        ];
        let ids = provider_image_ids(&messages);
        assert_eq!(
            ids.len(),
            4,
            "only declarations count, never the quoted body"
        );
        assert_eq!(ids[0], ids[2]);
        assert_eq!(ids[1], ids[3]);

        let filtered = omit_provider_image_ids(&messages, &[ids[0]]);
        assert_eq!(provider_image_ids(&filtered), vec![ids[1], ids[1]]);
        for message in &filtered[1..] {
            let parts = classify(&message.role, &message.content).unwrap();
            assert_eq!(parts.text, body);
            assert_eq!(parts.attachments, vec![image_marker(second), audio.clone()]);
        }
        let envelope: serde_json::Value = serde_json::from_str(&filtered[1].content).unwrap();
        assert_eq!(envelope["tool_call_id"], "call-1");
        assert!(envelope.get("data").unwrap().is_null());
        assert_eq!(envelope["extra"], serde_json::json!({"preserve": true}));
        assert_eq!(
            serde_json::to_value(omit_provider_image_ids(&messages, &[])).unwrap(),
            serde_json::to_value(&messages).unwrap()
        );
        assert_eq!(
            classify("tool", &messages[1].content).unwrap().attachments,
            attachments
        );
    }

    #[test]
    fn provider_image_filter_leaves_legacy_and_empty_carriers_inert() {
        let reference = "data:image/png;base64,AAAA";
        let body = format!("quoted [IMAGE:{reference}]");
        let messages = vec![
            ChatMessage::user("inspect"),
            ChatMessage::tool(body.clone()),
            ChatMessage::tool(serde_json::json!({"content": body}).to_string()),
            ChatMessage::tool(serde_json::json!({"content": body, "attachments": []}).to_string()),
            ChatMessage::user(format!("[Tool results]\n{body}")),
            ChatMessage::user(render_prompt_tool_carrier(&body, &[])),
        ];
        assert!(provider_image_ids(&messages).is_empty());
        let omitted = [ProviderImageId::from_reference(reference)];
        assert_eq!(
            serde_json::to_value(omit_provider_image_ids(&messages, &omitted)).unwrap(),
            serde_json::to_value(&messages).unwrap()
        );
    }

    #[tokio::test]
    async fn provider_image_recovery_tracks_declared_images_not_quoted_markers() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("image.png");
        std::fs::write(&path, valid_png()).unwrap();
        let target = path.to_string_lossy().to_string();
        let body = "quoted [IMAGE:/tmp/not-an-attachment.png]";
        let attachments = [image_marker(&target)];
        let messages = vec![
            ChatMessage::user(format!("inspect [IMAGE:{target}]")),
            ChatMessage::tool(native_carrier(
                "call-1",
                body,
                std::slice::from_ref(&target),
            )),
            ChatMessage::user(render_prompt_tool_carrier(body, &attachments)),
        ];
        let config = MultimodalConfig {
            allow_remote_fetch: false,
            ..Default::default()
        };
        let prepared = prepare_messages_for_provider(&messages, &config)
            .await
            .unwrap();
        assert!(prepared.contains_images);
        assert_eq!(prepared.submitted_image_ids.len(), 3);
        assert_eq!(
            prepared.newest_user_image_ids,
            vec![prepared.submitted_image_ids[0]]
        );
        let replay = omit_provider_image_ids(&prepared.messages, &prepared.submitted_image_ids);
        assert!(provider_image_ids(&replay).is_empty());
        for message in &replay[1..] {
            let parts = classify(&message.role, &message.content).unwrap();
            assert_eq!(parts.text, body);
            assert!(parts.attachments.is_empty());
        }
        assert_eq!(
            classify("tool", &messages[1].content).unwrap().attachments,
            attachments
        );
    }

    /// A GIF whose image descriptor claims a frame larger than the logical screen.
    ///
    /// The LZW payload is 1×1 (the same `GIF_VALID_1X1_LZW` data), but the
    /// image descriptor advertises `frame_dim × frame_dim`. This exercises the
    /// path where the decoder's `local_limits.reserve_buffer(frame.width,
    /// frame.height)` uses the descriptor size rather than the logical screen
    /// size. The GIF decoder accepts this header; whether the allocation
    /// succeeds depends on whether the limits already clamp to the screen.
    fn oversized_descriptor_gif(screen: u16, frame_dim: u16) -> Vec<u8> {
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&screen.to_le_bytes()); // logical width
        gif.extend_from_slice(&screen.to_le_bytes()); // logical height
        gif.extend_from_slice(&[0x80, 0x00, 0x00]); // global color table, 2 entries
        gif.extend_from_slice(&[0x00, 0x00, 0x00]); // black
        gif.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // white
        gif.push(0x2C); // image separator
        gif.extend_from_slice(&0u16.to_le_bytes()); // left
        gif.extend_from_slice(&0u16.to_le_bytes()); // top
        gif.extend_from_slice(&frame_dim.to_le_bytes()); // frame width (oversized)
        gif.extend_from_slice(&frame_dim.to_le_bytes()); // frame height (oversized)
        gif.push(0x00); // no local color table
        gif.extend_from_slice(&GIF_VALID_1X1_LZW);
        gif.push(GIF_TRAILER);
        gif
    }

    #[tokio::test]
    async fn gif_frame_descriptor_exceeding_logical_screen_is_rejected() {
        // A GIF image descriptor may claim frame dimensions larger than the
        // logical screen. In `image` 0.25.10, the per-frame buffer is sized
        // from the descriptor (`src/codecs/gif.rs:326-331`) rather than the
        // logical screen, so a 4×4 frame in a 2×2 screen allocates 4×4×4 = 64
        // bytes while `projected_allocation` and the returned `Frame` see only
        // 2×2. The aggregate charge would therefore be 16 bytes (2×2 screen
        // peak) while 64 bytes were actually allocated.
        //
        // Clamping `max_image_width/height` to the logical screen before
        // `set_limits` causes the decoder to refuse the descriptor before its
        // buffer is allocated. A GIF whose frames stay within the screen is
        // unaffected.
        //
        // Screen=2, frame=4: frame buffer = 4*4*4 = 64 B; screen = 2*2*4 = 16 B.
        let gif = oversized_descriptor_gif(2, 4);
        let error = validate_image_content("big-frame.gif", "image/gif", &gif, u64::MAX)
            .await
            .expect_err(
                "a GIF whose frame descriptor exceeds the logical screen must be rejected \
                 before the oversized buffer is allocated",
            );

        // The *reason* is what matters here, not merely that it failed.
        //
        // In `image` 0.25.10 the order is: `local_limits.reserve_buffer(...)`
        // (the limit check), then `vec![0; buffer_size]` (the allocation), then
        // `read_into_buffer` (which is where a short LZW stream reports EOF).
        // Without the screen clamp the descriptor passes the limit check and
        // the oversized buffer is allocated, and the failure surfaces later as
        // a truncation error — after the memory was already taken. Asserting on
        // the limit message is what pins the rejection to the pre-allocation
        // check rather than to the decode that follows it.
        let reason = error.to_string();
        assert!(
            reason.contains("Image size exceeds limit"),
            "the descriptor must be refused by the dimension limit before allocation, \
             not by a later decode failure; got: {reason}"
        );

        // A normal animated GIF whose frames stay within the logical screen must
        // still be accepted: the dimension clamp must not break ordinary GIFs.
        let mut ordinary = two_frame_gif(&GIF_VALID_1X1_LZW);
        ordinary.push(GIF_TRAILER);
        validate_image_content("ordinary.gif", "image/gif", &ordinary, u64::MAX)
            .await
            .expect("an animated GIF whose frames match the logical screen must be accepted");
    }
    // ── attachment-identity contract: tool text is never scanned ──────────

    #[tokio::test]
    async fn prepare_never_promotes_native_carrier_body_markers() {
        // DECISIVE: a text-only tool result whose body carries a fake count
        // header and a marker to an existing, valid PNG. The carrier declared
        // zero attachments, so nothing in the body may be promoted, and the
        // body must survive byte for byte.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("fake-body-marker.png");
        std::fs::write(
            &image_path,
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
        )
        .unwrap();
        let body = format!(
            "[Tool attachments: 1]\n[IMAGE:{}]\nplain tool output",
            image_path.display()
        );

        let messages = vec![ChatMessage::tool(native_carrier("tc1", &body, &[]))];
        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();

        assert!(!prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);
        assert_eq!(prepared.messages[0].content, messages[0].content);
        let parsed =
            zeroclaw_api::tool_carrier::parse_native_tool_carrier(&prepared.messages[0].content)
                .unwrap();
        assert!(parsed.declared);
        assert!(parsed.attachments.is_empty());
        assert_eq!(parsed.text, body);
        assert_eq!(count_image_markers(&prepared.messages), 0);
    }

    #[tokio::test]
    async fn prepare_never_promotes_prompt_carrier_body_markers() {
        // DECISIVE, prompt shape: the count header says zero, so the body's
        // fake header and real-file marker are body.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("fake-prompt-body-marker.png");
        std::fs::write(
            &image_path,
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
        )
        .unwrap();
        let body = format!(
            "<tool_result name=\"shell\">cat notes.txt\n[Tool attachments: 1]\n[IMAGE:{}]\n</tool_result>",
            image_path.display()
        );

        let messages = vec![ChatMessage::user(prompt_carrier(&body, &[]))];
        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();

        assert!(!prepared.contains_images);
        assert_eq!(prepared.messages.len(), 1);
        assert_eq!(prepared.messages[0].content, messages[0].content);
        let parsed =
            zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&prepared.messages[0].content)
                .unwrap();
        assert!(parsed.declared);
        assert!(parsed.attachments.is_empty());
        assert_eq!(parsed.text, body);
    }

    #[tokio::test]
    async fn prepare_warns_once_on_legacy_carrier_body_markers() {
        // Observability: a pre-upgrade or third-party carrier with marker
        // syntax in its body is visible as one WARN per request, with counts
        // only — never marker text.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let body = format!(
            "saw a marker in source: [IMAGE:/tmp/source-example.png]\n{}",
            "x".repeat(80)
        );
        let messages = vec![
            ChatMessage::user("read the file".to_string()),
            ChatMessage::tool(
                serde_json::json!({
                    "tool_call_id": "tc1",
                    "content": body,
                })
                .to_string(),
            ),
        ];
        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();
        assert!(!prepared.contains_images);
        assert_eq!(
            prepared.messages[1].content, messages[1].content,
            "a legacy carrier passes through untouched"
        );

        let record = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Ok(value)
                        if value.get("message").and_then(|v| v.as_str())
                            == Some(
                                "legacy tool-result carrier body contains image marker syntax; treated as text, not attachments",
                            ) =>
                    {
                        break value
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        panic!("broadcast closed before the legacy-carrier warning arrived")
                    }
                }
            }
        })
        .await
        .expect("legacy-carrier warning should arrive");

        let attrs = record.get("attributes").expect("record carries attributes");
        assert_eq!(
            attrs.get("image_marker_count").and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            attrs.get("native_carriers").and_then(|v| v.as_u64()),
            Some(1)
        );
        assert!(
            !serde_json::to_string(&record)
                .unwrap()
                .contains("/tmp/source-example.png"),
            "the warning must not carry marker text"
        );

        // C6: exactly ONE matching record for one preparation. The original
        // assertion stopped at the first match, so a second emission would
        // have passed unnoticed. Emission is synchronous inside
        // `prepare_messages_for_provider`, so anything beyond the first is
        // already buffered here.
        let mut extra_matches = 0usize;
        while let Ok(value) = rx.try_recv() {
            if value.get("message").and_then(|v| v.as_str())
                == Some(
                    "legacy tool-result carrier body contains image marker syntax; treated as text, not attachments",
                )
            {
                extra_matches += 1;
            }
        }
        assert_eq!(
            extra_matches, 0,
            "one preparation must emit the legacy-carrier warning exactly once"
        );
    }

    #[tokio::test]
    async fn legacy_carrier_warns_once_per_preparation_not_once_per_request() {
        // C6: a runtime-to-compatible request prepares the same history
        // twice — the runtime's vision-route preparation, then the
        // compatible provider's `normalize_messages_for_upstream` — so a
        // surviving current-turn legacy body warns once per preparation,
        // twice per request. Two is accepted and pinned here: the layers
        // share no per-request state, and gating the second emission would
        // mean threading a "already warned" flag through message values, a
        // wider change than the log noise it removes.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let marker =
            zeroclaw_api::tool_carrier::marker_line(&image_marker("/tmp/source-example.png"));
        let body = format!("saw a marker in source: {marker}\n{}", "x".repeat(80));
        let messages = vec![
            ChatMessage::user("read the file".to_string()),
            ChatMessage::tool(
                serde_json::json!({
                    "tool_call_id": "tc1",
                    "content": body,
                })
                .to_string(),
            ),
        ];

        // The runtime pass (vision_route.rs), then the compatible pass
        // (normalize_messages_for_upstream) over the first pass's output.
        let first = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();
        let second = prepare_messages_for_provider(&first.messages, &MultimodalConfig::default())
            .await
            .unwrap();
        assert_eq!(
            second.messages[1].content, messages[1].content,
            "the legacy carrier survives both passes untouched"
        );

        let mut matches = 0usize;
        while let Ok(value) = rx.try_recv() {
            if value.get("message").and_then(|v| v.as_str())
                == Some(
                    "legacy tool-result carrier body contains image marker syntax; treated as text, not attachments",
                )
            {
                matches += 1;
            }
        }
        assert_eq!(
            matches, 2,
            "once per preparation invocation, twice for the runtime-then-compatible request shape"
        );
    }

    #[test]
    fn strip_message_media_keeps_carrier_bodies_verbatim() {
        // No-vision degrade: a carrier with marker-looking body text keeps the
        // body byte for byte; only declared attachments drop.
        let body = "the source contains [IMAGE:/tmp/example.png] as literal text";
        let declared = ChatMessage::tool(native_carrier(
            "tc1",
            body,
            &["/tmp/real-attachment.png".to_string()],
        ));
        let stripped = strip_message_media(&declared);
        let parsed =
            zeroclaw_api::tool_carrier::parse_native_tool_carrier(&stripped.content).unwrap();
        assert!(parsed.declared);
        assert!(parsed.attachments.is_empty());
        assert_eq!(parsed.text, body);

        // Legacy carrier: nothing to degrade, nothing to rewrite.
        let legacy = ChatMessage::tool(
            serde_json::json!({
                "tool_call_id": "tc1",
                "content": body,
            })
            .to_string(),
        );
        assert_eq!(strip_message_media(&legacy).content, legacy.content);

        // User messages still degrade their markers as before.
        let user = ChatMessage::user("look at this [IMAGE:/tmp/a.png]".to_string());
        assert_eq!(
            strip_message_media(&user).content,
            format!("look at this {MEDIA_PLACEHOLDER}")
        );
    }

    #[test]
    fn parse_user_message_image_refs_lifts_only_carrier_attachments() {
        // Declared carrier: image lines lift, other lines stay, body verbatim.
        let content = zeroclaw_api::tool_carrier::render_prompt_tool_carrier(
            "<tool_result name=\"shell\">ls\n</tool_result>",
            &[
                image_marker("/tmp/a.png"),
                zeroclaw_api::media::AttachmentReference {
                    target: "/tmp/clip.ogg".to_string(),
                    kind: zeroclaw_api::media::AttachmentKind::Audio,
                },
            ],
        );
        let (text, refs) = parse_user_message_image_refs(&content);
        assert_eq!(refs, vec!["/tmp/a.png".to_string()]);
        // The image line lifts; the audio line stays as a carried, non-image
        // attachment line, and the header count reflects what is left.
        let audio_line =
            zeroclaw_api::tool_carrier::marker_line(&zeroclaw_api::media::AttachmentReference {
                target: "/tmp/clip.ogg".to_string(),
                kind: zeroclaw_api::media::AttachmentKind::Audio,
            });
        assert_eq!(
            text.lines().take(3).collect::<Vec<_>>(),
            vec![
                zeroclaw_api::tool_carrier::TOOL_RESULTS_PREFIX,
                "[Tool attachments: 1]",
                audio_line.as_str(),
            ]
        );
        assert!(text.contains("<tool_result name=\"shell\">"));

        // Legacy carrier: no refs, text untouched.
        let legacy = "[Tool results]\nbody mentions [IMAGE:/tmp/fake.png]";
        let (text, refs) = parse_user_message_image_refs(legacy);
        assert!(refs.is_empty());
        assert_eq!(text, legacy);

        // Plain user text keeps the marker-lifting behavior.
        let user_text = "see [IMAGE:/tmp/a.png] now";
        let (text, refs) = parse_user_message_image_refs(user_text);
        assert_eq!(refs, vec!["/tmp/a.png".to_string()]);
        // Marker lifting keeps the surrounding spaces, exactly as before.
        assert_eq!(text, "see  now");
    }

    #[tokio::test]
    async fn prepare_keeps_image_when_audio_attachment_drops_from_declared_carrier() {
        // C1: the audio sanitizer used to run before carriers were parsed, so
        // a declared carrier's audio marker line was rewritten, the count no
        // longer matched, and the strict parser degraded the whole carrier to
        // legacy — the image was lost with it. Audio now drops from the
        // declared list: the image lifts, the body stays verbatim, and the
        // carrier never falls back to legacy.
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("mixed.png");
        std::fs::write(&image_path, valid_png()).unwrap();
        let attachments = vec![
            image_marker(image_path.display().to_string()),
            zeroclaw_api::media::AttachmentReference {
                target: "/tmp/clip.ogg".to_string(),
                kind: zeroclaw_api::media::AttachmentKind::Audio,
            },
        ];
        let body = "tool text body";
        let content = zeroclaw_api::tool_carrier::render_prompt_tool_carrier(body, &attachments);
        let messages = vec![ChatMessage::user(content)];

        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();

        assert!(
            prepared.contains_images,
            "the image must survive the audio drop"
        );
        assert_eq!(prepared.messages.len(), 1);
        let parsed =
            zeroclaw_api::tool_carrier::parse_prompt_tool_carrier(&prepared.messages[0].content)
                .expect("still a carrier, never legacy");
        assert!(parsed.declared, "the carrier must not degrade to legacy");
        assert_eq!(parsed.text, body, "the body stays verbatim");
        // The image attachment is normalized to a data URI and survives; the
        // audio attachment is gone from the declared list.
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(
            parsed.attachments[0].kind,
            zeroclaw_api::media::AttachmentKind::Image
        );
        assert!(parsed.attachments[0].target.starts_with("data:image/"));
    }

    fn write_png(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, valid_png()).unwrap();
        path
    }

    fn contents(prepared: &PreparedMessages) -> Vec<&str> {
        prepared
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect()
    }

    fn image_turn_history(dir: &std::path::Path) -> Vec<ChatMessage> {
        let path = write_png(dir, "photo.png");
        vec![
            ChatMessage::system("sys"),
            ChatMessage::user(format!("[IMAGE:{}]\nwhat is this?", path.display())),
            ChatMessage::assistant("a cat"),
        ]
    }

    /// The follow-up keeps its text byte-for-byte, leading indentation
    /// included, with the note appended after it.
    #[tokio::test]
    async fn text_only_followup_after_an_image_is_told_no_new_image_is_attached() {
        let temp = tempfile::tempdir().unwrap();
        let mut history = image_turn_history(temp.path());
        history.push(ChatMessage::user("    and this one?"));

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .unwrap();

        assert_eq!(
            prepared.messages[3].content,
            format!("    and this one?\n\n{EARLIER_IMAGES_NOTE}")
        );
        // The earlier image is still sent, for deferred access, and carries no note.
        assert!(prepared.messages[1].content.contains("data:image"));
        assert!(!prepared.messages[1].content.contains(EARLIER_IMAGES_NOTE));
        assert_eq!(prepared.messages[0].content, "sys");
        assert_eq!(prepared.messages[2].content, "a cat");
        assert!(prepared.contains_images);
        assert!(prepared.newest_user_image_ids.is_empty());
    }

    #[tokio::test]
    async fn text_before_the_first_image_gets_no_note() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_png(temp.path(), "photo.png");
        let history = vec![
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi"),
            ChatMessage::user(format!("[IMAGE:{}] look", path.display())),
        ];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .unwrap();

        assert_eq!(prepared.messages[0].content, "hello");
        assert!(!prepared.messages[2].content.contains(EARLIER_IMAGES_NOTE));
    }

    /// The note depends only on a message and the ones before it, so a later
    /// request leaves every earlier message byte-identical: the prompt-cache
    /// contract the image-cap eviction test above pins as well.
    #[tokio::test]
    async fn earlier_images_note_is_stable_across_requests() {
        let temp = tempfile::tempdir().unwrap();
        let config = MultimodalConfig::default();
        let mut history = image_turn_history(temp.path());
        history.push(ChatMessage::user("and this one?"));
        let first = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        history.push(ChatMessage::assistant("there is no new image"));
        history.push(ChatMessage::user("how many photos did I send?"));
        let second = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        assert_eq!(
            contents(&first)[..],
            contents(&second)[..first.messages.len()],
            "earlier messages must stay byte-identical"
        );
        assert_eq!(
            second.messages[5].content,
            format!("how many photos did I send?\n\n{EARLIER_IMAGES_NOTE}")
        );
    }

    /// The note is decided from the input, not from what the cap leaves: a
    /// follow-up keeps its note after the image it followed is evicted.
    #[tokio::test]
    async fn earlier_images_note_survives_eviction_of_the_earlier_image() {
        let temp = tempfile::tempdir().unwrap();
        let [a, b] = ["a.png", "b.png"].map(|name| write_png(temp.path(), name));
        let config = MultimodalConfig {
            max_images: 1,
            ..Default::default()
        };
        let mut history = vec![
            ChatMessage::user(format!("[IMAGE:{}]", a.display())),
            ChatMessage::assistant("one"),
            ChatMessage::user("follow-up"),
        ];
        let first = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        history.push(ChatMessage::assistant("two"));
        history.push(ChatMessage::user(format!("[IMAGE:{}]", b.display())));
        let second = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        assert_eq!(second.messages[0].content, IMAGE_REMOVED_PLACEHOLDER);
        assert_eq!(
            first.messages[2].content,
            format!("follow-up\n\n{EARLIER_IMAGES_NOTE}")
        );
        assert_eq!(first.messages[2].content, second.messages[2].content);
    }

    /// The same holds when the age limit strips the earlier image.
    #[tokio::test]
    async fn earlier_images_note_survives_the_age_trim_of_the_earlier_image() {
        let temp = tempfile::tempdir().unwrap();
        let config = MultimodalConfig {
            max_image_turns: 2,
            ..Default::default()
        };
        let mut history = image_turn_history(temp.path());
        history.push(ChatMessage::user("follow-up"));
        let first = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        history.push(ChatMessage::assistant("two"));
        history.push(ChatMessage::user("one more"));
        let second = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();

        assert!(first.messages[1].content.contains("data:image"));
        assert!(!second.messages[1].content.contains("data:image"));
        assert_eq!(
            first.messages[3].content,
            format!("follow-up\n\n{EARLIER_IMAGES_NOTE}")
        );
        assert_eq!(first.messages[3].content, second.messages[3].content);
    }

    /// Quarantine and recovery drop images from prepared messages, which a
    /// provider then prepares again; a message that lost its images there is
    /// an image message, not a text-only follow-up.
    #[tokio::test]
    async fn a_message_whose_images_were_omitted_is_not_noted_on_a_second_pass() {
        let temp = tempfile::tempdir().unwrap();
        // Image identity is the encoded payload, so each image needs its own
        // bytes for the omission below to pick out only the later two.
        let [a, b, c] = [1, 2, 3].map(|size| {
            let path = temp.path().join(format!("{size}.png"));
            std::fs::write(&path, real_png(size, size)).unwrap();
            path
        });
        let history = vec![
            ChatMessage::user(format!("[IMAGE:{}] first", a.display())),
            ChatMessage::assistant("one"),
            ChatMessage::user(format!("[IMAGE:{}] what about this?", b.display())),
            ChatMessage::assistant("two"),
            ChatMessage::user(format!("[IMAGE:{}]", c.display())),
            ChatMessage::assistant("three"),
            ChatMessage::user("next"),
        ];
        let config = MultimodalConfig::default();

        let prepared = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        let omitted =
            omit_provider_image_ids(&prepared.messages, &prepared.submitted_image_ids[1..]);
        let again = prepare_messages_for_provider(&omitted, &config)
            .await
            .unwrap();

        assert!(again.messages[0].content.contains("data:image"));
        assert_eq!(
            again.messages[2].content.trim_end(),
            format!("what about this?\n\n{IMAGE_REMOVED_PLACEHOLDER}")
        );
        assert_eq!(
            again.messages[4].content.trim_end(),
            IMAGE_REMOVED_PLACEHOLDER
        );
        assert_eq!(
            again.messages[6]
                .content
                .matches(EARLIER_IMAGES_NOTE)
                .count(),
            1
        );
    }

    /// A message whose marker was refused keeps the fixed refusal note; a
    /// second pass must not mistake it for a text-only follow-up.
    #[tokio::test]
    async fn a_refused_marker_after_an_earlier_image_is_not_noted_on_a_second_pass() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_png(temp.path(), "photo.png");
        let oversized = "A".repeat(MAX_IMAGE_MARKER_BYTES + 1);
        let history = vec![
            ChatMessage::user(format!("[IMAGE:{}]", path.display())),
            ChatMessage::assistant("one"),
            ChatMessage::user(format!("caption [IMAGE:data:image/png;base64,{oversized}]")),
            ChatMessage::assistant("two"),
            ChatMessage::user("and this one?"),
        ];
        let config = MultimodalConfig::default();

        let once = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        let twice = prepare_messages_for_provider(&once.messages, &config)
            .await
            .unwrap();

        assert!(
            once.messages[2]
                .content
                .contains(REJECTED_IMAGE_MARKER_NOTE)
        );
        assert!(!twice.messages[2].content.contains(EARLIER_IMAGES_NOTE));
        assert_eq!(contents(&once), contents(&twice));
    }

    /// Tool-result carriers are neither noted nor counted as earlier user
    /// images: only an image the user sent makes a later message a follow-up.
    #[tokio::test]
    async fn tool_result_carriers_neither_get_nor_trigger_the_note() {
        let temp = tempfile::tempdir().unwrap();
        let [tool_image, user_image] =
            ["tool.png", "user.png"].map(|name| write_png(temp.path(), name));
        let history = vec![
            ChatMessage::user("look this up"),
            ChatMessage::assistant("calling"),
            ChatMessage::user(prompt_carrier(
                "Generated",
                &[tool_image.display().to_string()],
            )),
            ChatMessage::assistant("done"),
            ChatMessage::user("thanks"),
            ChatMessage::assistant("ok"),
            ChatMessage::user(format!("[IMAGE:{}] and this", user_image.display())),
            ChatMessage::assistant("calling"),
            ChatMessage::user(prompt_carrier("tool output", &[])),
        ];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .unwrap();

        assert_eq!(prepared.messages[4].content, "thanks");
        assert!(!prepared.messages[8].content.contains(EARLIER_IMAGES_NOTE));
    }

    /// Quoting the could-not-load wording mid-sentence is still a text-only
    /// follow-up; only the note as preparation writes it marks a failed image.
    #[tokio::test]
    async fn quoting_the_could_not_load_wording_does_not_suppress_the_note() {
        let temp = tempfile::tempdir().unwrap();
        let mut history = image_turn_history(temp.path());
        let question = format!("why did it say 2 {SKIPPED_IMAGE_NOTE_TAIL}?");
        history.push(ChatMessage::user(question.clone()));

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .unwrap();

        assert_eq!(
            prepared.messages[3].content,
            format!("{question}\n\n{EARLIER_IMAGES_NOTE}")
        );
    }

    /// Providers prepare messages the runtime already prepared, so a second
    /// pass must leave the request unchanged: no repeated note, and no note on
    /// a message whose image the first pass removed.
    #[tokio::test]
    async fn preparing_prepared_messages_again_changes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let [a, b, c] = ["a.png", "b.png", "c.png"].map(|name| write_png(temp.path(), name));
        let history = vec![
            ChatMessage::system("sys"),
            ChatMessage::user(format!("[IMAGE:{}]", a.display())),
            ChatMessage::assistant("one"),
            ChatMessage::user(format!("[IMAGE:{}]\ncaption", b.display())),
            ChatMessage::assistant("two"),
            ChatMessage::user(format!("[IMAGE:{}]", c.display())),
            ChatMessage::assistant("three"),
            ChatMessage::user("and this one?"),
        ];
        let config = MultimodalConfig {
            max_images: 2,
            ..Default::default()
        };

        let once = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        let twice = prepare_messages_for_provider(&once.messages, &config)
            .await
            .unwrap();

        assert_eq!(contents(&once), contents(&twice));
        assert_eq!(once.messages[1].content, IMAGE_REMOVED_PLACEHOLDER);
        assert_eq!(once.messages[3].content, "caption");
        assert_eq!(
            once.messages[7].content,
            format!("and this one?\n\n{EARLIER_IMAGES_NOTE}")
        );
    }

    /// A message whose image failed to load keeps only text and the
    /// could-not-load note; a second pass must not mistake it for a text-only
    /// follow-up.
    #[tokio::test]
    async fn a_failed_image_after_an_earlier_one_is_not_noted_on_a_second_pass() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_png(temp.path(), "photo.png");
        let missing = temp.path().join("missing.png");
        let history = vec![
            ChatMessage::user(format!("[IMAGE:{}]", path.display())),
            ChatMessage::assistant("one"),
            ChatMessage::user(format!("[IMAGE:{}]\ncaption", missing.display())),
            ChatMessage::assistant("two"),
            ChatMessage::user("and this one?"),
        ];
        let config = MultimodalConfig::default();

        let once = prepare_messages_for_provider(&history, &config)
            .await
            .unwrap();
        let twice = prepare_messages_for_provider(&once.messages, &config)
            .await
            .unwrap();

        assert!(once.messages[2].content.contains(SKIPPED_IMAGE_NOTE_TAIL));
        assert!(!once.messages[2].content.contains(EARLIER_IMAGES_NOTE));
        assert_eq!(contents(&once), contents(&twice));
    }

    /// Prose that merely contains the marker prefix is not an earlier image. A
    /// later real image keeps preparation off the no-image fast path, so the
    /// text-only message in between is actually checked.
    #[tokio::test]
    async fn prose_that_only_contains_the_marker_prefix_is_not_an_earlier_image() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_png(temp.path(), "photo.png");
        let history = vec![
            ChatMessage::user("attach files with [IMAGE:<path>] markers"),
            ChatMessage::assistant("noted"),
            ChatMessage::user("thanks"),
            ChatMessage::assistant("sure"),
            ChatMessage::user(format!("[IMAGE:{}] look", path.display())),
        ];

        let prepared = prepare_messages_for_provider(&history, &MultimodalConfig::default())
            .await
            .unwrap();

        assert_eq!(prepared.messages[2].content, "thanks");
        assert!(prepared.messages[4].content.contains("data:image"));
    }

    #[test]
    fn image_preparation_uses_installed_nat64_policy() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.security.nat64_prefixes = vec!["2001:67c:2b0:db32::/96".into()];
        let policy = ImagePreparationPolicy::for_turn(&config.multimodal, Some(&config));
        let ips = ["2001:67c:2b0:db32::c000:201".parse().unwrap()];
        assert!(validate_remote_image_ips("images.example", &ips, &[]).is_ok());
        assert!(validate_remote_image_ips("images.example", &ips, policy.nat64_prefixes).is_err());
    }

    #[tokio::test]
    async fn resolve_remote_image_addrs_preserves_public_ipv6_literals() {
        let url = "https://[2606:4700:4700::1111]/img.png";
        let parsed = reqwest::Url::parse(url).unwrap();
        let port = parsed.port_or_known_default().unwrap();
        let (host, addrs) = resolve_remote_image_addrs(url, &parsed, port)
            .await
            .expect("public IPv6 literal must resolve without bracket error");
        assert_eq!(host, "2606:4700:4700::1111");
        assert_eq!(addrs, vec!["[2606:4700:4700::1111]:443".parse().unwrap()]);
        let ips: Vec<_> = addrs.iter().map(std::net::SocketAddr::ip).collect();
        assert!(validate_remote_image_ips(&host, &ips, &[]).is_ok());
        assert!(
            build_pinned_remote_image_client(
                url,
                &host,
                &addrs,
                &zeroclaw_config::schema::ProxyConfig::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn pinned_remote_image_client_rejects_conflicting_runtime_proxy() {
        let proxy = zeroclaw_config::schema::ProxyConfig {
            enabled: true,
            http_proxy: Some("http://127.0.0.1:8888".into()),
            scope: zeroclaw_config::schema::ProxyScope::Zeroclaw,
            ..Default::default()
        };
        let addr: std::net::SocketAddr = "93.184.216.34:443".parse().unwrap();
        let err = build_pinned_remote_image_client(
            "https://example.com/img.png",
            "example.com",
            &[addr],
            &proxy,
        )
        .expect_err("configured runtime proxy must be refused to preserve DNS pin");
        assert!(err.to_string().contains("DNS pinning"));
    }

    #[tokio::test]
    async fn pinned_remote_image_client_uses_direct_transport_ignoring_system_proxy() {
        use axum::{Router, routing::get};
        let app = Router::new().route("/img.png", get(|| async { "direct-ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });

        let disabled_proxy = zeroclaw_config::schema::ProxyConfig::default();
        let client = build_pinned_remote_image_client(
            "http://example.invalid/img.png",
            "example.invalid",
            &[addr],
            &disabled_proxy,
        )
        .unwrap();
        let body = client
            .get(format!("http://example.invalid:{}/img.png", addr.port()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "direct-ok");
        server.abort();
    }

    #[tokio::test]
    async fn typed_user_attachment_is_normalized_without_scanning_literal_body() {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("typed.png");
        std::fs::write(&image, valid_png()).unwrap();
        let message =
            ChatMessage::user("literal [IMAGE:/tmp/not-an-attachment]").with_attachments(vec![
                AttachmentReference {
                    target: image.display().to_string(),
                    kind: AttachmentKind::Image,
                },
            ]);

        let prepared = prepare_messages_for_provider(&[message], &MultimodalConfig::default())
            .await
            .unwrap();
        let output = &prepared.messages[0];
        assert!(prepared.contains_images);
        assert_eq!(output.content, "literal [IMAGE:/tmp/not-an-attachment]");
        assert_eq!(output.attachments.len(), 1);
        assert!(
            output.attachments[0]
                .target
                .starts_with("data:image/png;base64,")
        );
    }

    #[tokio::test]
    async fn typed_tool_result_attachment_is_counted_and_stale_images_are_removed() {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("tool.png");
        std::fs::write(&image, valid_png()).unwrap();
        let result = ChatMessage::tool_result(zeroclaw_api::model_provider::ToolResultMessage {
            tool_call_id: "tc1".into(),
            tool_name: "inspect".into(),
            success: Some(true),
            content: "tool body [IMAGE:/tmp/literal]".into(),
            attachments: vec![AttachmentReference {
                target: image.display().to_string(),
                kind: AttachmentKind::Image,
            }],

            session_prompt_tool_result: false,
        });
        let messages = vec![ChatMessage::user("next turn"), result.clone()];
        assert_eq!(count_image_markers(&messages), 1);
        let prepared = prepare_messages_for_provider(&messages, &MultimodalConfig::default())
            .await
            .unwrap();
        assert_eq!(prepared.messages[1].content, result.content);
        assert!(
            prepared.messages[1].attachments[0]
                .target
                .starts_with("data:image/png;base64,")
        );

        let stale = vec![result, ChatMessage::user("new turn")];
        let prepared = prepare_messages_for_provider(&stale, &MultimodalConfig::default())
            .await
            .unwrap();
        assert!(prepared.messages[0].attachments.is_empty());
        assert_eq!(
            prepared.messages[0].content,
            "tool body [IMAGE:/tmp/literal]"
        );
    }

    #[tokio::test]
    async fn typed_image_cap_keeps_newest_attachment_without_scanning_tool_body() {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("newest.png");
        std::fs::write(&image, valid_png()).unwrap();
        let message = ChatMessage::tool_result(zeroclaw_api::model_provider::ToolResultMessage {
            tool_call_id: "tc1".into(),
            tool_name: "inspect".into(),
            success: Some(true),
            content: "literal [IMAGE:/tmp/not-owned]".into(),
            attachments: vec![
                image_marker("/tmp/absent-old-attachment.png"),
                image_marker(image.display().to_string()),
            ],

            session_prompt_tool_result: false,
        });
        let config = MultimodalConfig {
            max_images: 1,
            ..MultimodalConfig::default()
        };
        let prepared = prepare_messages_for_provider(&[message], &config)
            .await
            .unwrap();
        assert!(prepared.contains_images);
        assert_eq!(
            prepared.messages[0].content,
            "literal [IMAGE:/tmp/not-owned]"
        );
        assert_eq!(prepared.messages[0].attachments.len(), 1);
        assert!(
            prepared.messages[0].attachments[0]
                .target
                .starts_with("data:image/png;base64,")
        );
    }

    #[tokio::test]
    async fn typed_empty_tool_attachments_do_not_parse_a_json_looking_body() {
        let body = serde_json::json!({
            "content": "quoted text",
            "attachments": [{ "kind": "image", "target": "/tmp/not-owned.png" }],
        })
        .to_string();
        let message = ChatMessage::tool_result(zeroclaw_api::model_provider::ToolResultMessage {
            tool_call_id: "tc1".into(),
            tool_name: "inspect".into(),
            success: Some(true),
            content: body.clone(),
            attachments: Vec::new(),

            session_prompt_tool_result: false,
        });
        assert_eq!(count_image_markers(std::slice::from_ref(&message)), 0);
        assert_eq!(strip_message_media(&message).content, body);
        let prepared = prepare_messages_for_provider(&[message], &MultimodalConfig::default())
            .await
            .unwrap();
        assert!(!prepared.contains_images);
        assert_eq!(prepared.messages[0].content, body);
        assert!(prepared.messages[0].attachments.is_empty());
    }
}

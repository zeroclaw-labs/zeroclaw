//! Streaming-text guards: protocol-fragment buffering and `<think>` tag stripping.

use crate::protocol_detect::{
    complete_json_fence_protocol_state, complete_non_protocol_json,
    find_embedded_protocol_candidate_start, find_incomplete_protocol_candidate_start,
    json_fence_body, longest_suffix_matching_prefix, splits_closed_value,
    starts_suspicious_protocol_prefix, starts_suspicious_tag_or_fence_prefix,
};
use crate::{
    EXAMPLE_FRAMING_WINDOW, ProseContext, SPECIAL_TOKEN_TOOL_CALL_OPEN, TERMINAL_MARKERS,
    ToolProtocolEnvelopeKind, classify_tool_protocol_envelope, contains_parseable_tool_call,
    contains_tool_call_block, contains_tool_call_opener, contains_tool_protocol_tag_call,
    embedded_tool_protocol_envelope_mentions_known_tool, has_reply_example_context,
    looks_like_malformed_tool_protocol_envelope_for_known_tools, looks_like_tool_protocol_envelope,
    looks_like_tool_protocol_example, looks_like_tool_protocol_example_after, names_known_tool,
    strip_trailing_terminal_markers, tool_protocol_envelope_mentions_known_tool,
    unframed_embedded_protocol_after,
};
use std::collections::HashSet;

/// Streaming-safe terminal marker stripper.
///
/// Strips trailing terminal markers (`TERMINAL_MARKERS`) from streaming text
/// chunks. Handles markers split across multiple chunks, stacked markers, and
/// markers with arbitrary whitespace between them.
///
/// The state machine holds only the possible marker or whitespace suffix. This
/// keeps ordinary text streaming immediately while retaining enough bytes to
/// recognize a marker split across deltas. In particular, a delta ending in a
/// complete marker remains pending until the next delta confirms that it is
/// terminal metadata rather than inline prose.
#[derive(Debug, Default)]
pub struct StreamTerminalMarkerStripper {
    pending: String,
}

/// Return the longest terminal-marker prefix that `text` ends with. This lets
/// the state machine hold a marker split across chunk boundaries until the
/// next chunk determines whether it is protocol metadata or inline text.
fn longest_terminal_marker_prefix(text: &str) -> Option<usize> {
    TERMINAL_MARKERS
        .iter()
        .flat_map(|marker| (1..marker.len()).map(move |len| &marker[..len]))
        .filter(|prefix| text.ends_with(prefix))
        .map(str::len)
        .max()
}

impl StreamTerminalMarkerStripper {
    pub fn new() -> Self {
        Self {
            pending: String::new(),
        }
    }

    /// Push a chunk and return visible text with terminal markers stripped.
    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }

        self.pending.push_str(chunk);

        let mut hold_start = self.pending.len();
        loop {
            let before = hold_start;
            let ws_trimmed = self.pending[..hold_start].trim_end().len();

            let mut stripped = false;
            for marker in TERMINAL_MARKERS {
                if self.pending[..ws_trimmed].ends_with(marker) {
                    hold_start = ws_trimmed - marker.len();
                    stripped = true;
                    break;
                }
            }
            if !stripped
                && let Some(prefix_len) =
                    longest_terminal_marker_prefix(&self.pending[..ws_trimmed])
            {
                hold_start = ws_trimmed - prefix_len;
                stripped = true;
            }
            if !stripped {
                hold_start = before;
                break;
            }
            if hold_start == 0 {
                return String::new();
            }
        }

        if hold_start == self.pending.len() {
            return std::mem::take(&mut self.pending);
        }

        let result = self.pending[..hold_start].to_string();
        self.pending.drain(..hold_start);
        result
    }

    /// Finish the stream and return any remaining visible text.
    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }

        // An incomplete marker followed only by ordinary whitespace is prose,
        // so the final flush delegates to the non-streaming stripper rather
        // than discarding the pending suffix unconditionally.
        strip_trailing_terminal_markers(&self.pending)
    }
}

/// Which guard detector suppressed a candidate and where the candidate
/// began, so a suppression can be diagnosed from the trace log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolSuppressionDiagnostic {
    /// One of `tool_result`, `function_call`, `tagged`, `malformed`,
    /// `embedded`, `active_tool_json`.
    pub detector: &'static str,
    /// Byte offset of the candidate into the released-then-pending text:
    /// a UTF-8 byte offset into the model text after `<think>` tag and
    /// terminal-marker stripping (the text the guard itself receives on
    /// each push), not raw provider bytes and not a token index.
    pub candidate_offset: usize,
}

#[derive(Debug, Default)]
pub struct StreamTextGuard {
    // Chunks can split `"toolcalls"` / `<tool_call>` and other protocol
    // shapes across deltas, so a chunk that may contain a candidate is
    // buffered whole (prose ahead of the candidate stays releasable) and
    // candidate text keeps accumulating once one is seeded.
    pending: String,
    pending_candidate_start: Option<usize>,
    /// How many backticks at the end of the last delta wait for the next one,
    /// which may label them as a tool-call fence.
    held_backticks: usize,
    /// The tail of the prose already forwarded, so a candidate can be judged
    /// with the same framing the completed-response check sees: an example
    /// introduced in an earlier delta must not be suppressed here and
    /// rejected later for no reason.
    recent_prose: String,
    /// What the prose dropped before `recent_prose` left open. The cut falls
    /// at the start of a line where the parser has nothing open. Only when more
    /// than [`MAX_RETAINED_PROSE`] offers no such line is it cut elsewhere, and
    /// then no words on the rest of the cut line frame anything.
    recent_prose_context: ProseContext,
    /// How much of `recent_prose` is known to offer no line to cut at.
    recent_prose_checked: usize,
    /// Where the value that held up the last cut ends in `recent_prose`. No
    /// cut can fall before it, so the prose is not read again until then.
    recent_prose_value_end: usize,
    /// Whether any prose released so far carried the loose example wording
    /// the completed-response check judges a tagged or fenced example by,
    /// over the whole reply. Kept apart from `recent_prose`, whose window
    /// is the clause-level framing for bare objects and forgets an
    /// introduction that arrived more than a few hundred bytes earlier.
    example_context_released: bool,
    known_tool_names: HashSet<String>,
    has_active_tools: bool,
    private_special_tokens_only: bool,
    special_token_example: bool,
    special_token_private: bool,
    // Text already delivered to the caller before the current candidate
    // was established: it is part of the message, not protocol, and it
    // positions any later candidate past the start of the message.
    released_bytes: usize,
    released_prose: bool,
    pub suppress_forwarding: bool,
    pub suppressed_protocol: bool,
    pub suppression: Option<ProtocolSuppressionDiagnostic>,
}

/// Byte offset of the outermost JSON object opener in `text` that has not
/// been closed by the end of `text`, ignoring braces inside string
/// literals. Only a brace that opens an object (`{` followed by a quoted
/// key) counts, so a brace in prose does not; a JSON string cannot span a
/// line, so a quote left open in prose stops mattering at the next line
/// break. `None` when every such opener is closed, or there is none.
fn first_unclosed_opener(text: &str) -> Option<usize> {
    let mut stack: Vec<usize> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let bytes = text.as_bytes();
    for (offset, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' || ch == '\n' {
                in_string = false;
            }
            continue;
        }
        match ch {
            // An inch mark or unmatched quote in prose must not hide the
            // first object. Only quotes inside an object start JSON strings.
            '"' if !stack.is_empty() => in_string = true,
            '{' => {
                let rest = &bytes[offset + 1..];
                let opens_object = rest
                    .iter()
                    .find(|b| !b.is_ascii_whitespace())
                    .is_some_and(|b| *b == b'"');
                if opens_object {
                    stack.push(offset);
                }
            }
            '}' => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.first().copied()
}

/// Whether the open object that begins `open_object` reads as a tool
/// result: it names the result correlation key and no call-shaped key, so
/// a model could only be quoting it. Any call-shaped key (the envelope
/// keys, or the python stub's) makes it a call, whatever else it carries.
fn open_prefix_is_result_shape(open_object: &str) -> bool {
    if !open_object.contains("\"tool_call_id\"") {
        return false;
    }
    let remainder = open_object.replace("\"tool_call_id\"", "");
    ![
        "\"tool_calls\"",
        "\"toolcalls\"",
        "\"function_call\"",
        "\"arguments\"",
        "\"parameters\"",
        "\"name\"",
        "\"function\"",
        "\"call_id\"",
        "\"tool_code\"",
        "\"tool_name\"",
    ]
    .iter()
    .any(|key| remainder.contains(key))
}

/// Whether a value nested inside the JSON `text` parses to (one level below
/// its root) embeds a protocol object naming an active tool. The root is
/// the caller's business; this catches a call envelope riding inside a
/// result's content, which the result exemption must not let through.
fn nested_values_embed_protocol(text: &str, known_tool_names: &HashSet<String>) -> bool {
    let trimmed = text.trim();
    let body = json_fence_body(trimmed).unwrap_or(trimmed);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let children: Vec<&serde_json::Value> = match &value {
        serde_json::Value::Object(map) => map.values().collect(),
        serde_json::Value::Array(items) => items.iter().collect(),
        _ => Vec::new(),
    };
    children.into_iter().any(|child| {
        matches!(
            child,
            serde_json::Value::Object(_) | serde_json::Value::Array(_)
        ) && embedded_tool_protocol_envelope_mentions_known_tool(
            &child.to_string(),
            known_tool_names,
        )
    })
}

/// The byte offset just past the leading complete JSON value in `text`,
/// when `text` begins (after whitespace) with a value that has fully
/// arrived. `None` when there is no complete leading value: the text does
/// not start with one, or the first value is still being streamed.
fn leading_complete_json_value_end(text: &str) -> Option<usize> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    match stream.next() {
        Some(Ok(_)) => Some(stream.byte_offset()),
        _ => None,
    }
}

/// The candidate opens with a JSON container whose root value has not
/// terminated: more of the value may still arrive, so a verdict that
/// rests on a substring signal alone cannot be final yet.
fn opens_with_unterminated_container(text: &str) -> bool {
    let trimmed = text.trim_start();
    (trimmed.starts_with('{') || trimmed.starts_with('['))
        && leading_complete_json_value_end(trimmed).is_none()
}

/// A result-shaped fragment whose root never parses as a complete
/// leading JSON value, and which carries no call-shaped key and no call
/// the parser reads (tagged or untagged), names nothing the parser can
/// execute; after a prose preamble it is a quotation of the result
/// shape, delivered at finish. A candidate whose leading value
/// completed is the classifier's business, whatever text follows the
/// value. Leading (offset 0) fragments are not covered: a result shape
/// that leads the message is withheld, as before.
fn is_inert_result_fragment(text: &str) -> bool {
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return false;
    }
    // A root whose leading value completed is the completed-envelope
    // classifier's business: a released result shape is its judgement,
    // and a shape the classifier rejects stays withheld. The fragment
    // case is a root that never yields a complete leading value: cut
    // off mid-value, or syntactically broken so no prefix parses.
    if leading_complete_json_value_end(trimmed).is_some() {
        return false;
    }
    if !trimmed.contains("\"tool_call_id\"") {
        return false;
    }
    // A call-shaped key can name something the parser would execute.
    // The correlation key's result spelling embeds the shorter call-id
    // spelling, so the call-shaped keys are matched only after that
    // longer form is removed.
    let remainder = trimmed.replace("\"tool_call_id\"", "");
    for key in [
        "\"tool_calls\"",
        "\"toolcalls\"",
        "\"function_call\"",
        "\"arguments\"",
        "\"parameters\"",
        "\"name\"",
        "\"function\"",
        "\"call_id\"",
    ] {
        if remainder.contains(key) {
            return false;
        }
    }
    // A fragment carrying any call the parser reads is not a harmless
    // quotation: tagged markup, and also the untagged GLM-style
    // `tool/param>value` lines and `TOOL_CALL` blocks, which carry no tag
    // marker for the tagged check to find. The finish-time detector and
    // fallback paths must not release it where the base guard withheld
    // the malformed candidate.
    !contains_parseable_tool_call(trimmed)
}

/// A parsed JSON value whose own top level carries one of the keys the
/// call-shaped envelopes use (or an array item's top level does): such
/// a value names something the parser might execute, so a result shape
/// carrying one is withheld like a call, not quoted like a result.
/// Top level only — a quoted result whose nested content mentions a
/// name field is still a result.
fn has_call_shaped_top_level_key(value: &serde_json::Value) -> bool {
    let keys = [
        "tool_calls",
        "toolcalls",
        "function_call",
        "arguments",
        "parameters",
        "name",
        "function",
        "call_id",
    ];
    let object_has_key = |object: &serde_json::Map<String, serde_json::Value>| {
        keys.iter().any(|key| object.contains_key(*key))
    };
    match value {
        serde_json::Value::Object(object) => object_has_key(object),
        serde_json::Value::Array(items) => items
            .iter()
            .any(|item| item.as_object().is_some_and(object_has_key)),
        _ => false,
    }
}

/// A result-shaped value the guard may deliver as quoted prose after a
/// preamble: the classifier calls it a tool result, and no top-level
/// key of the parsed value — or of the body a json-labelled fence wraps
/// it in — is call-shaped. A flat object carrying both shapes is
/// withheld like the call it also shapes, so every release path and the
/// detector gate on this one check.
fn is_releasable_result(text: &str) -> bool {
    if !matches!(
        classify_tool_protocol_envelope(text),
        Some(ToolProtocolEnvelopeKind::ToolResult)
    ) {
        return false;
    }
    let trimmed = text.trim();
    let body = json_fence_body(trimmed).unwrap_or(trimmed);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    !has_call_shaped_top_level_key(&value)
}

/// A result-shaped value that is also a python tool stub for a tool
/// active this turn: `tool_name` and `tool_code` both carried, with the
/// name resolving to an active tool. The classifier calls such a stub a
/// result on its correlation key, while the completed-response detector
/// rejects it as a stub; the guard must not release what the detector
/// would reject. A stub naming a tool that is not active, or a result
/// carrying only one of the two fields, is judged as the detector judges
/// it: a quotation.
fn result_is_active_tool_stub(text: &str, known_tool_names: &HashSet<String>) -> bool {
    let trimmed = text.trim();
    let body = json_fence_body(trimmed).unwrap_or(trimmed);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let is_active_stub = |object: &serde_json::Map<String, serde_json::Value>| {
        object
            .get("tool_code")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|code| !code.trim().is_empty())
            && object
                .get("tool_name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| names_known_tool(name, known_tool_names))
    };
    match &value {
        serde_json::Value::Object(object) => is_active_stub(object),
        serde_json::Value::Array(items) => items
            .iter()
            .any(|item| item.as_object().is_some_and(is_active_stub)),
        _ => false,
    }
}

/// The release predicate every quoted-result path applies: a releasable
/// result that is not a python tool stub for an active tool.
fn is_releasable_result_for(text: &str, known_tool_names: &HashSet<String>) -> bool {
    is_releasable_result(text) && !result_is_active_tool_stub(text, known_tool_names)
}

/// The end of a json-labelled fence opening the candidate, as a byte
/// offset into the candidate just past the fence's close, together with
/// the trimmed body the fence wraps. The candidate must open with a
/// fence whose language line is `json`; whether that body is a shape the
/// guard may release as quoted prose is the caller's judgement — the
/// shared release predicate, which also applies the tagged rejection
/// `evaluate_pending` orders before any quoted-result release. The close
/// is the first three-backtick run after the opening line, so a run
/// inside the quoted body ends the span early: choosing the wrong close
/// can only move where a release splits the text, because the body test
/// runs on exactly the span the release would deliver, and that test
/// rejects a span opening a call whose closer could follow the close. A
/// fence with no close yet waits while the stream runs; at finish the
/// rest of the candidate is the body and the end is the candidate's end.
fn quoted_result_fence_end(candidate: &str, finalizing: bool) -> Option<(usize, &str)> {
    let rest = candidate.strip_prefix("```")?;
    let first_newline = rest.find("\n")?;
    let language = rest[..first_newline].trim().trim_end_matches("\r");
    if !language.eq_ignore_ascii_case("json") {
        return None;
    }
    let body_start = "```".len() + first_newline + 1;
    let body_with_close = &candidate[body_start..];
    let (body, end) = match body_with_close.find("```") {
        Some(close_start) => (
            &body_with_close[..close_start],
            body_start + close_start + "```".len(),
        ),
        None => {
            if !finalizing {
                return None;
            }
            (body_with_close, candidate.len())
        }
    };
    Some((end, body.trim()))
}

/// Whether `text` carries a quoted key that a tool call or tool result uses.
fn names_protocol_key(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["\"tool", "\"function", "\"call"]
        .iter()
        .any(|key| lower.contains(key))
}

const TOOL_CALL_FENCES: [&str; 2] = ["```tool", "```invoke"];

/// Whether `text` starts with a tool-call fence, or could once more follows.
fn may_open_tool_call_fence(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    !lower.is_empty()
        && TOOL_CALL_FENCES
            .iter()
            .any(|fence| lower.starts_with(fence) || fence.starts_with(&lower))
}

/// Whether `text` stops partway through the opener of a tool-call fence, so
/// that the next delta decides whether it is one.
fn ends_inside_fence_opener(text: &str) -> bool {
    let tail_start = text.floor_char_boundary(text.len().saturating_sub("```invoke".len()));
    let tail = text[tail_start..].to_ascii_lowercase();
    TOOL_CALL_FENCES
        .iter()
        .any(|fence| longest_suffix_matching_prefix(&tail, fence) > 0)
}

/// The end of a closed json-labelled fence that opens the candidate and holds
/// plain data, once the reply goes on after it. A fence that names a protocol
/// key, opens call syntax or carries a named payload with arguments is `None`:
/// it stays held and is judged at finish, as is a fence that ends the reply.
fn data_fence_end(candidate: &str) -> Option<usize> {
    let (end, body) = quoted_result_fence_end(candidate, false)?;
    let trailing = candidate[end..].trim_start();
    if trailing.is_empty() || trailing.starts_with('`') {
        return None;
    }
    let is_call_shaped = names_protocol_key(body)
        || contains_tool_call_opener(body)
        || (body.contains("\"name\"")
            && (body.contains("\"arguments\"") || body.contains("\"parameters\"")));
    (!is_call_shaped).then_some(end)
}

/// How much forwarded prose the guard keeps when it finds no line start to cut
/// at. Long enough for a paragraph; short enough to rescan for each delta.
const MAX_RETAINED_PROSE: usize = 4 * 1024;

impl StreamTextGuard {
    pub fn new(available_tools: Option<&[String]>) -> Self {
        let available_tools = available_tools.unwrap_or(&[]);
        let known_tool_names = available_tools
            .iter()
            .map(|tool| tool.to_ascii_lowercase())
            .collect();
        Self {
            known_tool_names,
            has_active_tools: !available_tools.is_empty(),
            ..Self::default()
        }
    }

    /// Prose immediately before the current candidate: what was already
    /// forwarded plus the held prefix of this chunk.
    fn prose_before_candidate(&self) -> String {
        let prefix = self
            .pending_candidate_start
            .and_then(|start| self.pending.get(..start))
            .unwrap_or("");
        format!("{}{}", self.recent_prose, prefix)
    }

    /// The parser's teaching-example exemption, judged the way the
    /// completed-response check judges it: over the prose already streamed
    /// PLUS the candidate, so every embedded object is measured against the
    /// clause immediately before it, and withdrawn when the candidate still
    /// carries an unframed protocol object naming an active tool. Asking the
    /// candidate alone would miss a framing phrase that arrived in an earlier
    /// delta; asking the framing alone would let one illustrated example
    /// exempt a second, unframed leak after it.
    fn candidate_is_framed_example(&self, candidate: &str) -> bool {
        let prose_before = self.prose_before_candidate();
        // A tagged call is judged by the reply as a whole on the completed
        // path, so an introduction released long before the candidate still
        // counts here; a bare object is judged by the clause before it,
        // which `prose_before` carries.
        let reply_wide_example = self.example_context_released
            && (contains_tool_protocol_tag_call(candidate)
                || matches!(
                    classify_tool_protocol_envelope(candidate),
                    Some(ToolProtocolEnvelopeKind::TaggedToolCall)
                ));
        (reply_wide_example
            || looks_like_tool_protocol_example(candidate)
            || looks_like_tool_protocol_example_after(
                self.recent_prose_context,
                &format!("{prose_before}{candidate}"),
            ))
            && !unframed_embedded_protocol_after(
                self.recent_prose_context,
                &prose_before,
                candidate,
                &self.known_tool_names,
            )
    }

    /// Whether releasing `text` would stream a protocol object for an active
    /// tool. The candidate anchor is the last opener, but a release emits the
    /// WHOLE buffer, so a leak whose identifying key the anchor search does
    /// not recognize (a python tool stub, a unicode-escaped `tool_calls`, an
    /// envelope inside other JSON) would otherwise ride out ahead of the
    /// anchor. A tool-result shape quoted after a preamble is not a leak: the
    /// release paths deliver it as a quotation and judge it on their own
    /// terms.
    fn buffer_embeds_leak(&self, text: &str) -> bool {
        if !self.has_active_tools
            || !embedded_tool_protocol_envelope_mentions_known_tool(text, &self.known_tool_names)
        {
            return false;
        }
        if self.candidate_has_prose_prefix()
            && is_releasable_result_for(text, &self.known_tool_names)
            && !nested_values_embed_protocol(text, &self.known_tool_names)
        {
            return false;
        }
        let framing = &self.recent_prose;
        let context = self.recent_prose_context;
        !(looks_like_tool_protocol_example(text)
            || looks_like_tool_protocol_example_after(context, &format!("{framing}{text}")))
            || unframed_embedded_protocol_after(context, framing, text, &self.known_tool_names)
    }

    pub fn for_strict_text() -> Self {
        Self {
            private_special_tokens_only: true,
            ..Self::default()
        }
    }

    pub fn push(&mut self, chunk: &str) -> Option<String> {
        if self.suppress_forwarding || chunk.is_empty() {
            return None;
        }

        if self.held_backticks > 0 {
            let joined = "`".repeat(self.held_backticks) + chunk;
            if may_open_tool_call_fence(&joined) {
                self.held_backticks = 0;
                return self.push(&joined);
            }
            // Anything else is judged as if the backticks had never waited.
            let mut release = self.release_held_backticks();
            release.push_str(&self.push(chunk).unwrap_or_default());
            return Some(release);
        }

        if self.private_special_tokens_only {
            let opener = SPECIAL_TOKEN_TOOL_CALL_OPEN;
            self.pending.push_str(chunk);
            if let Some(start) = self.pending.find(opener) {
                self.pending_candidate_start = Some(start);
                return None;
            }
            let suffix = longest_suffix_matching_prefix(&self.pending, opener);
            let release_end = self.pending.len() - suffix;
            self.pending_candidate_start = None;
            if release_end == 0 {
                return None;
            }
            let retained = self.pending.split_off(release_end);
            let release = std::mem::replace(&mut self.pending, retained);
            self.note_released(&release);
            return Some(release);
        }

        // A chunk carrying a full protocol pattern (a key, tag, or fence) is
        // evaluated as soon as it is buffered; a speculative seed from a
        // bare delimiter is not: the fragment alone can look like protocol
        // while the completed shape is ordinary prose, so it waits for more
        // candidate text.
        let mut evaluate_now = false;
        if self.pending.is_empty() && !starts_suspicious_protocol_prefix(chunk) {
            // Buffer the whole chunk with the candidate offset intact: the
            // prose ahead of the candidate is not protocol and stays
            // releasable if the candidate itself is suppressed or resolved.
            if let Some(start) = find_embedded_protocol_candidate_start(chunk) {
                self.pending_candidate_start = Some(start);
                self.pending.push_str(chunk);
                evaluate_now = true;
            } else if let Some(start) = find_incomplete_protocol_candidate_start(chunk) {
                self.pending_candidate_start = Some(start);
                self.pending.push_str(chunk);
            } else {
                if self.buffer_embeds_leak(chunk) {
                    return self.suppress_protocol("embedded");
                }
                let release = self.release_plain(chunk.to_string());
                return (!release.is_empty()).then_some(release);
            }
        } else {
            self.pending.push_str(chunk);
            evaluate_now = true;
        }

        if !evaluate_now {
            return None;
        }
        self.evaluate_pending(false)
    }

    /// Finalize with the whole response and the host's private-protocol policy.
    pub fn finish_with_context(
        &mut self,
        response: &str,
        is_private_protocol: impl FnOnce(&str) -> bool,
    ) -> Option<String> {
        if self.pending.contains(SPECIAL_TOKEN_TOOL_CALL_OPEN) {
            let context = if response.is_empty() {
                &self.pending
            } else {
                response
            };
            self.special_token_example = looks_like_tool_protocol_example(context);
            self.special_token_private = is_private_protocol(context);
        }
        self.finish()
    }

    pub fn finish(&mut self) -> Option<String> {
        if self.suppress_forwarding {
            return None;
        }
        let mut forwarded = String::new();
        if !self.pending.is_empty() {
            // A result-shape release re-scans its remainder into a new
            // candidate, so keep resolving while the buffer still holds
            // decidable text.
            while !self.suppress_forwarding && !self.pending.is_empty() {
                let Some(text) = self.evaluate_pending(true) else {
                    // The fallback is the whole-buffer malformed verdict
                    // for a candidate the model is not quoting: a
                    // preamble ahead of it does not make a call envelope
                    // legitimate. An inert result fragment after a
                    // preamble was released by the detector, and the
                    // same judgement holds here, whichever delta carried
                    // the preamble.
                    let candidate_start = self.pending_candidate_start.unwrap_or(0);
                    let candidate = self.pending.get(candidate_start..).unwrap_or(&self.pending);
                    if !(self.candidate_has_prose_prefix() && is_inert_result_fragment(candidate))
                        && looks_like_malformed_tool_protocol_envelope_for_known_tools(
                            &self.pending,
                            &self.known_tool_names,
                        )
                        && let Some(prefix) = self.suppress_protocol("malformed")
                    {
                        forwarded.push_str(&prefix);
                    }
                    break;
                };
                forwarded.push_str(&text);
            }
            if !self.suppressed_protocol
                && !self.pending.is_empty()
                && let Some(tail) = self.release_pending()
            {
                forwarded.push_str(&tail);
            }
        }
        if !self.suppress_forwarding {
            forwarded.push_str(&self.release_held_backticks());
        }
        (!forwarded.is_empty()).then_some(forwarded)
    }

    /// Judge the buffered candidate, returning released text when the
    /// candidate resolves as ordinary prose and leaving it buffered while
    /// no verdict can be reached. The order of the checks:
    ///
    /// 1. Quoted result fence: a prose-prefixed candidate opening with a
    ///    json-labelled fence whose body is a result shape is delivered
    ///    through the fence's close, and the remainder is re-seeded like
    ///    a fresh chunk.
    /// 2. Prefix wait: a candidate still opening with a tag or fence
    ///    prefix is left to accumulate until finish, when it is judged in
    ///    full.
    /// 3. Example: the parser's explicit teaching-example exception skips
    ///    every suppression check.
    /// 4. Tagged: tagged tool-call markup, a machine directive withheld
    ///    wherever it appears.
    /// 5. Result shape: a prose-prefixed candidate whose leading complete
    ///    JSON value is a tool result with no call-shaped top-level key
    ///    is delivered through the end of that value, and the remainder
    ///    is re-seeded like a fresh chunk.
    /// 6. Detectors: the parser-side suppression sequence, in which an
    ///    invalid-JSON result fragment after a preamble is inert and
    ///    released at finish. A closed `TOOL_CALL` block they accept, as
    ///    they do when text follows it, is withheld like tagged markup.
    /// 7. Open call: while streaming, a prose-prefixed candidate that
    ///    opens call syntax waits for more text instead of reaching the
    ///    release in step 8, so a closer in a later delta is judged with
    ///    its opener.
    /// 8. Complete-fence state and complete non-protocol JSON, on the
    ///    candidate itself.
    /// 9. Settled prose: while streaming, an opener that the text after it
    ///    shows to be ordinary prose or code is let go, so the rest of the
    ///    reply streams.
    fn evaluate_pending(&mut self, finalizing: bool) -> Option<String> {
        let candidate_start = self.pending_candidate_start.unwrap_or(0);
        let candidate = self.pending.get(candidate_start..).unwrap_or(&self.pending);

        // A json-labelled fence quoting a result shape after a prose
        // preamble is a quotation like the bare shape: deliver the
        // preamble and the fence through its close, then re-scan the
        // remainder like a fresh chunk, so a second fence or a later
        // envelope behind the close is judged on its own. The quoted
        // body passes the same shared release predicate the bare result
        // path applies, so tagged-call markup inside the quoted shape is
        // withheld here exactly where the tagged rejection would
        // withhold it as the candidate itself.
        if self.candidate_has_prose_prefix()
            && let Some((end, body)) = quoted_result_fence_end(candidate, finalizing)
            && self.releases_as_quoted_result(candidate, body)
        {
            return self.release_through(candidate_start + end, finalizing);
        }

        if candidate.contains(SPECIAL_TOKEN_TOOL_CALL_OPEN) {
            if !finalizing {
                return None;
            }
            if self.special_token_private {
                return self.suppress_protocol("tagged");
            }
            if self.private_special_tokens_only || self.special_token_example {
                return self.release_pending();
            }
            if !looks_like_tool_protocol_example(candidate)
                && contains_tool_protocol_tag_call(candidate)
            {
                return self.suppress_protocol("tagged");
            }
        }

        if self.private_special_tokens_only {
            return self.release_pending();
        }

        if !finalizing && starts_suspicious_tag_or_fence_prefix(candidate) {
            let end = data_fence_end(candidate)?;
            return self.release_through(candidate_start + end, finalizing);
        }

        if !self.candidate_is_framed_example(candidate) {
            if contains_tool_protocol_tag_call(candidate) {
                return self.suppress_protocol("tagged");
            }
            if let Some(kind) = classify_tool_protocol_envelope(candidate)
                && matches!(kind, ToolProtocolEnvelopeKind::TaggedToolCall)
            {
                return self.suppress_protocol("tagged");
            }

            // A tool result with no call-shaped top-level key after a
            // prose preamble is quoted prose (the model cannot
            // legitimately emit a tool result): deliver the preamble plus
            // the completed object and re-scan the remainder like a fresh
            // chunk, so a later unquoted envelope in that remainder is
            // still withheld. An object that has not completed keeps
            // buffering, and at finish the detectors withhold it when it
            // carries a call-shaped key and release it when it does not.
            // The completed value passes the same shared release
            // predicate the fenced body does, so tagged-call markup
            // riding in the value is withheld on this path too.
            if self.candidate_has_prose_prefix()
                && candidate.trim_start().starts_with('{')
                && let Some(end) = leading_complete_json_value_end(candidate)
                && self.releases_as_quoted_result(candidate, &candidate[..end])
            {
                return self.release_through(candidate_start + end, finalizing);
            }

            if let Some(detector) = self.protocol_suppression_detector(candidate, finalizing) {
                return self.suppress_protocol(detector);
            }
            // Inside an object that is still arriving, the verdict waits with
            // the detectors' own; the opener keeps the candidate held.
            if (finalizing || !opens_with_unterminated_container(candidate))
                && contains_tool_call_block(candidate)
            {
                return self.suppress_protocol("tagged");
            }

            // A prose-prefixed candidate the release predicate refused for
            // an open call (the closer has not arrived) must not leave
            // through the complete-JSON release below either: the closer
            // seeds no candidate of its own, so the call would reach the
            // client in two pieces. It waits for more text; at finish the
            // whole candidate is judged with whatever closer arrived.
            if self.candidate_has_prose_prefix()
                && !finalizing
                && contains_tool_call_opener(candidate)
            {
                return None;
            }
        }

        if let Some(is_protocol) =
            complete_json_fence_protocol_state(candidate, &self.known_tool_names)
        {
            if is_protocol && self.has_active_tools {
                return self.suppress_protocol("function_call");
            }
            return self.release_pending();
        }

        if complete_non_protocol_json(candidate, &self.known_tool_names) {
            return self.release_pending();
        }

        if finalizing {
            return None;
        }
        self.release_settled_prose()
    }

    /// Release held text up to the first opener that could still start a
    /// protocol object, by the rule `push` applies to a fresh chunk. A bracket
    /// is held on sight because its key may arrive in a later delta; without
    /// this second look a link, a checkbox or a code block would hold the rest
    /// of the reply. Text that names a protocol key or opens call syntax stays
    /// held for the verdict at finish.
    fn release_settled_prose(&mut self) -> Option<String> {
        if names_protocol_key(&self.pending)
            || contains_tool_call_opener(&self.pending)
            || ends_inside_fence_opener(&self.pending)
        {
            return None;
        }
        let boundary =
            find_incomplete_protocol_candidate_start(&self.pending).unwrap_or(self.pending.len());
        let held = self.pending_candidate_start.unwrap_or(0);
        if self
            .pending
            .get(held..boundary)
            .is_none_or(|settled| settled.trim().is_empty())
            || splits_closed_value(&self.pending, boundary)
        {
            return None;
        }
        self.release_through(boundary, false)
    }

    /// Release the whole pending buffer as ordinary text: the candidate
    /// turned out not to be protocol. The buffer is judged whole first,
    /// because a release emits all of it, not only the candidate.
    fn release_pending(&mut self) -> Option<String> {
        if self.buffer_embeds_leak(&self.pending) {
            return self.suppress_protocol("embedded");
        }
        self.pending_candidate_start = None;
        let release = std::mem::take(&mut self.pending);
        self.note_released(&release);
        Some(release)
    }

    /// Text delivered to the caller before a later candidate appears: it
    /// is part of the message, not protocol, and it positions any later
    /// candidate past the start of the message. Its tail is kept as the
    /// framing a later candidate is judged against.
    fn release_held_backticks(&mut self) -> String {
        let backticks = "`".repeat(std::mem::take(&mut self.held_backticks));
        self.note_released(&backticks);
        backticks
    }

    /// Release text that holds no candidate, except backticks at its end that
    /// the next delta may label as a tool-call fence.
    fn release_plain(&mut self, mut text: String) -> String {
        let end = text.trim_end_matches('`').len();
        if may_open_tool_call_fence(&text[end..]) {
            self.held_backticks = text.len() - end;
            text.truncate(end);
        }
        self.note_released(&text);
        text
    }

    fn note_released(&mut self, text: &str) {
        self.released_bytes += text.len();
        self.released_prose |= !text.trim().is_empty();
        self.example_context_released |= has_reply_example_context(text);
        self.recent_prose.push_str(text);
        self.trim_recent_prose();
    }

    /// Drop released prose that can no longer frame a candidate, keeping at
    /// least the last [`EXAMPLE_FRAMING_WINDOW`] bytes twice over.
    fn trim_recent_prose(&mut self) {
        let prose = &self.recent_prose;
        let mut cut = prose.len().saturating_sub(EXAMPLE_FRAMING_WINDOW * 2);
        // A bracket is read together with the backticks around it, and a
        // character together with the backslash that escapes it, so the cut
        // never falls right after one of those.
        while cut > 0
            && cut < prose.len()
            && (!prose.is_char_boundary(cut) || b"`{}[]\\".contains(&prose.as_bytes()[cut - 1]))
        {
            cut += 1;
        }
        if cut < self.recent_prose_value_end {
            return;
        }
        let too_long = prose.len() > MAX_RETAINED_PROSE;
        let unchecked = prose.as_bytes().get(self.recent_prose_checked..cut);
        if !too_long && !unchecked.is_some_and(|bytes| bytes.contains(&b'\n')) {
            return;
        }
        let read = self.recent_prose_context.read(prose, cut);
        self.recent_prose_value_end = read.value_end.unwrap_or(0);
        if let Some(line_start) = read.last_line_start {
            self.recent_prose_context = ProseContext::line_start();
            self.recent_prose_checked = cut - line_start;
            self.recent_prose_value_end = self.recent_prose_value_end.saturating_sub(line_start);
            self.recent_prose.drain(..line_start);
        } else if let Some(context) = read.after_mid_line_cut.filter(|_| too_long) {
            self.recent_prose_context = context;
            self.recent_prose_checked = 0;
            self.recent_prose.drain(..cut);
        } else {
            self.recent_prose_checked = cut;
        }
    }

    /// Whether `span` — the body a json-labelled fence wraps, or the
    /// completed result value a release would deliver inside `candidate`
    /// — may be released as quoted prose. Every site that releases a
    /// result shape after a preamble gates on this one predicate, so the
    /// tagged rejection `evaluate_pending` applies before its own
    /// quoted-result releases cannot be bypassed by another release path:
    /// the span is rejected when it carries a call the parser reads in
    /// any syntax, opens call syntax whose closer has not arrived, or
    /// classifies as a tagged call envelope, unless the whole candidate
    /// reads as a teaching example (the same exemption and order
    /// `evaluate_pending` applies). The opener rule matters because the
    /// span is judged alone: a call opened inside a quoted result can
    /// close in text after the span, and that closer seeds no candidate
    /// of its own, so releasing the span would deliver the call in two
    /// pieces. A rejected span stays buffered and is judged with what
    /// follows. Otherwise the span faces the result test the release
    /// paths already apply: a releasable result, or a result fragment
    /// that never parses and carries neither a call-shaped key nor a call
    /// the parser reads in any syntax.
    fn releases_as_quoted_result(&self, candidate: &str, span: &str) -> bool {
        if !looks_like_tool_protocol_example(candidate) {
            if contains_tool_call_opener(span) || contains_parseable_tool_call(span) {
                return false;
            }
            if let Some(kind) = classify_tool_protocol_envelope(span)
                && matches!(kind, ToolProtocolEnvelopeKind::TaggedToolCall)
            {
                return false;
            }
        }
        is_releasable_result_for(span, &self.known_tool_names) || is_inert_result_fragment(span)
    }

    /// Release through `boundary`, a byte offset into `pending` just past
    /// the closing brace of a completed tool-result value, or the close
    /// of a json-labelled fence quoting a result shape, each after a
    /// prose preamble. The text through the boundary is prose plus a
    /// quoted result, so deliver it, then re-scan the remainder exactly
    /// as `push` treats a fresh chunk: a later unquoted envelope in that
    /// remainder is still found and withheld, with its own prose prefix
    /// released. Another completed result or quoted-result fence behind a
    /// prose preamble in the remainder releases the same way, so the
    /// re-scan loops instead of recursing.
    fn release_through(&mut self, mut boundary: usize, finalizing: bool) -> Option<String> {
        let mut release = String::new();
        loop {
            // The head is judged whole before it goes out, as every other
            // release is: the anchor sits on the LAST candidate, so a
            // closed leak ahead of a quoted result (a named result, an
            // envelope under an escaped key) rides in the head and must
            // be withheld, not delivered with the quotation.
            if self.buffer_embeds_leak(&self.pending[..boundary]) {
                if let Some(prefix) = self.suppress_protocol("embedded") {
                    release.push_str(&prefix);
                }
                return (!release.is_empty()).then_some(release);
            }
            let head = self.pending[..boundary].to_string();
            self.pending.drain(..boundary);
            self.pending_candidate_start = None;
            self.note_released(&head);
            release.push_str(&head);

            // Re-scan the remainder with the same routing `push` applies
            // to a fresh chunk: release it outright, or seed a candidate.
            if let Some(start) = find_embedded_protocol_candidate_start(&self.pending) {
                self.pending_candidate_start = Some(start);
                let candidate = self.pending.get(start..).unwrap_or(&self.pending);
                // The same quoted-result fence test `evaluate_pending`
                // applies first: a prose-prefixed candidate opening with
                // a json fence whose body passes the shared release
                // predicate releases through the fence's close, so
                // consecutive quoted-result fences drain through this
                // loop instead of recursing one `evaluate_pending` into
                // `release_through` pair per fence.
                if self.candidate_has_prose_prefix()
                    && let Some((end, body)) = quoted_result_fence_end(candidate, finalizing)
                    && self.releases_as_quoted_result(candidate, body)
                {
                    boundary = start + end;
                    continue;
                }
                if self.candidate_has_prose_prefix()
                    && candidate.trim_start().starts_with('{')
                    && let Some(end) = leading_complete_json_value_end(candidate)
                    && self.releases_as_quoted_result(candidate, &candidate[..end])
                {
                    boundary = start + end;
                    continue;
                }
                // Plain-data fences drain here too, for the same reason.
                if !finalizing && let Some(end) = data_fence_end(candidate) {
                    boundary = start + end;
                    continue;
                }
                // A full pattern is evaluated immediately, exactly like
                // `push` treats a fresh chunk carrying one.
                //
                // `evaluate_pending` on this candidate cannot reach a
                // branch that calls `release_through` again for it: the
                // loop has already tested the same predicates
                // (`candidate_has_prose_prefix` plus the shared release
                // predicate over the fence body or the completed leading
                // value, via the same finders' candidate start) on this
                // exact candidate with unchanged guard state, and both
                // returned false here. Its remaining outcomes — the
                // prefix wait, a suppression, or a whole-buffer release —
                // never re-enter `release_through`, so the re-scan stays
                // iterative no matter how many quoted shapes follow.
                if let Some(text) = self.evaluate_pending(finalizing) {
                    release.push_str(&text);
                }
                return Some(release);
            }
            if let Some(start) = find_incomplete_protocol_candidate_start(&self.pending) {
                // A speculative seed waits for more candidate text, exactly
                // like `push` treats a fresh chunk whose delimiter may yet
                // be ordinary prose JSON.
                self.pending_candidate_start = Some(start);
                return Some(release);
            }
            // `push` judges a chunk that opens with a bracket as a candidate
            // of its own, a bare call among them. Only the detectors run here:
            // a quotation is released on the next delta or at finish, so the
            // re-scan stays iterative.
            if starts_suspicious_protocol_prefix(&self.pending) {
                self.pending_candidate_start = Some(0);
                if !self.candidate_is_framed_example(&self.pending)
                    && let Some(detector) =
                        self.protocol_suppression_detector(&self.pending, finalizing)
                {
                    self.suppress_protocol(detector);
                }
                return Some(release);
            }
            // Plain text with no candidate: release it the way `push`
            // releases a candidate-free chunk, leak check included.
            if self.buffer_embeds_leak(&self.pending) {
                self.suppress_protocol("embedded");
                return Some(release);
            }
            let tail = std::mem::take(&mut self.pending);
            release.push_str(&self.release_plain(tail));
            return Some(release);
        }
    }

    /// A candidate has a prose prefix when prose was already released or
    /// is buffered ahead of it. A preamble makes a tool-result shape
    /// quoted prose (the model cannot legitimately emit a tool result),
    /// but it never legitimizes a tool-call envelope.
    fn candidate_has_prose_prefix(&self) -> bool {
        let candidate_start = self.pending_candidate_start.unwrap_or(0);
        self.released_prose
            || self
                .pending
                .get(..candidate_start)
                .is_some_and(|prefix| !prefix.trim().is_empty())
    }

    /// Withhold from the candidate onward: record which detector fired
    /// and where the candidate began, deliver the text buffered ahead of
    /// the candidate, and stop forwarding the rest of the stream. Only a
    /// candidate that starts at offset 0 of the pending buffer clears the
    /// whole buffer; text already delivered by `push` never sits in the
    /// buffer, so it is never delivered twice.
    fn suppress_protocol(&mut self, detector: &'static str) -> Option<String> {
        let candidate_start = self.pending_candidate_start.unwrap_or(0);
        self.suppression = Some(ProtocolSuppressionDiagnostic {
            detector,
            candidate_offset: self.released_bytes + candidate_start,
        });
        // The finders anchor a candidate at the LAST opener, so a stub whose
        // string content holds a brace of its own is anchored inside itself:
        // the text ahead of the anchor then carries the stub's own opening,
        // not only prose. Only the prose ahead of the outermost unclosed
        // opener is released; the rest is the withheld object. A result
        // shape left open ahead of the anchor is the one exception: a model
        // cannot emit a result, so that text is a quotation and is delivered
        // through the anchor, as the quoted-result release delivers it.
        let prefix = &self.pending[..candidate_start];
        let prose_end = match first_unclosed_opener(prefix) {
            // The open object is judged whole, anchor and all: a call-shaped
            // key behind the anchor still makes it a call.
            Some(opener) if !open_prefix_is_result_shape(&self.pending[opener..]) => opener,
            _ => candidate_start,
        };
        // The prose ahead of the anchor is judged whole too: a closed leak
        // sitting there is not the anchor and has no unclosed opener, so
        // nothing else would stop it from going out with the prose.
        let release = (prose_end > 0 && !self.buffer_embeds_leak(&self.pending[..prose_end]))
            .then(|| self.pending[..prose_end].to_string());
        self.pending.clear();
        self.pending_candidate_start = None;
        self.suppress_forwarding = true;
        self.suppressed_protocol = true;
        release
    }

    fn looks_like_active_tool_json(&self, text: &str) -> bool {
        if self.known_tool_names.is_empty() {
            return false;
        }

        let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) else {
            return false;
        };

        match value {
            serde_json::Value::Array(items) => {
                !items.is_empty() && items.iter().all(|item| self.is_known_tool_payload(item))
            }
            serde_json::Value::Object(_) => self.is_known_tool_payload(&value),
            _ => false,
        }
    }

    fn is_known_tool_payload(&self, value: &serde_json::Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };

        let (name, has_args) =
            if let Some(function) = object.get("function").and_then(|value| value.as_object()) {
                (
                    function
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| object.get("name").and_then(serde_json::Value::as_str)),
                    function.contains_key("arguments")
                        || function.contains_key("parameters")
                        || object.contains_key("arguments")
                        || object.contains_key("parameters"),
                )
            } else {
                (
                    object.get("name").and_then(serde_json::Value::as_str),
                    object.contains_key("arguments") || object.contains_key("parameters"),
                )
            };

        let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
            return false;
        };

        has_args && names_known_tool(name, &self.known_tool_names)
    }

    /// Which detector (if any) marks `text` as an internal tool-protocol
    /// envelope that must be withheld from channel output: a malformed
    /// envelope, a classified envelope (a tool result leading the message,
    /// or a call-shaped envelope naming a registered tool), protocol-only
    /// JSON, or active-tool JSON. A preamble ahead of a tool-result shape
    /// makes it quoted prose the model cannot legitimately emit, while
    /// call-shaped envelopes (malformed or valid, naming a known tool) are
    /// the ordinary non-native tool-call leak and are withheld even after
    /// a preamble.
    fn protocol_suppression_detector(&self, text: &str, finalizing: bool) -> Option<&'static str> {
        let prose_prefixed = self.candidate_has_prose_prefix();

        if looks_like_malformed_tool_protocol_envelope_for_known_tools(text, &self.known_tool_names)
        {
            // A substring signal on a fragment cannot tell a leaking call
            // from an arriving quoted result: the object is buffered
            // either way, so the verdict waits for its close or the end of
            // the stream; a cut-off object with a call-shaped key is
            // withheld at finish, and one with none is released.
            if prose_prefixed && !finalizing && opens_with_unterminated_container(text) {
                return None;
            }
            // A result-shaped fragment whose root never completes,
            // with no call-shaped key, names nothing the parser can
            // execute, so after a preamble it is a quotation of the
            // result shape, delivered at finish. Past this detector the
            // candidate matches neither the complete-fence step nor the
            // complete-JSON step, and the finish fallback releases an
            // inert candidate on the same terms, so the outcome does
            // not depend on which delta carried the preamble.
            if prose_prefixed && finalizing && is_inert_result_fragment(text) {
                return None;
            }
            return Some("malformed");
        }

        if let Some(kind) = classify_tool_protocol_envelope(text) {
            if matches!(kind, ToolProtocolEnvelopeKind::ToolResult) {
                // A tool result is never legitimate model output, so it is
                // withheld whenever it leads the message, whether or not
                // tool specs reached this guard (text-protocol turns hand
                // the guard none while the model still cannot emit
                // results).
                if !prose_prefixed {
                    return Some("tool_result");
                }
                // A releasable result behind a preamble was already
                // delivered by the result-shape release (or is still
                // buffering); one whose top level carries a call-shaped
                // key names something the parser might execute, so it is
                // withheld like the call it also shapes.
                if is_releasable_result_for(text, &self.known_tool_names) {
                    return None;
                }
                return Some("tool_result");
            }
            if self.has_active_tools
                && tool_protocol_envelope_mentions_known_tool(text, &self.known_tool_names)
            {
                return Some("function_call");
            }
            // A classified call-shaped envelope is judged solely by the
            // verdict above: with no tool active for the turn it is not a
            // leak, and a tool name that is unknown to the active set is
            // left to the parse-issue detectors downstream.
            return None;
        }

        // Parsed JSON that carries protocol-only fields but cannot yield a valid
        // tool call is an internal protocol failure, not user-facing text.
        if looks_like_tool_protocol_envelope(text) {
            return Some("malformed");
        }

        // A protocol object for an active tool embedded in the held-back text
        // (a python tool stub, or an envelope inside other JSON) is valid JSON
        // that the checks above do not recognize; releasing it would stream a
        // leak the final response check then rejects. A quoted tool result
        // after a preamble was already handled above.
        if self.has_active_tools
            && embedded_tool_protocol_envelope_mentions_known_tool(text, &self.known_tool_names)
        {
            return Some("embedded");
        }

        if self.looks_like_active_tool_json(text) {
            return Some("active_tool_json");
        }

        None
    }
}

#[derive(Debug, Default)]
pub struct StreamThinkTagStripper {
    pending: String,
    in_think: bool,
}

impl StreamThinkTagStripper {
    const START_TAG: &'static str = "<think>";
    const END_TAG: &'static str = "</think>";

    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }

        let mut input = std::mem::take(&mut self.pending);
        input.push_str(chunk);
        let mut visible = String::new();

        loop {
            if self.in_think {
                if let Some(end) = input.find(Self::END_TAG) {
                    input = input[end + Self::END_TAG.len()..].to_string();
                    self.in_think = false;
                    continue;
                }

                let keep_len = longest_suffix_matching_prefix(&input, Self::END_TAG);
                if keep_len > 0 {
                    self.pending = input[input.len() - keep_len..].to_string();
                }
                return visible;
            }

            if let Some(start) = input.find(Self::START_TAG) {
                visible.push_str(&input[..start]);
                input = input[start + Self::START_TAG.len()..].to_string();
                self.in_think = true;
                continue;
            }

            let keep_len = longest_suffix_matching_prefix(&input, Self::START_TAG);
            if keep_len > 0 {
                let emit_len = input.len() - keep_len;
                visible.push_str(&input[..emit_len]);
                self.pending = input[emit_len..].to_string();
            } else {
                visible.push_str(&input);
            }
            return visible;
        }
    }

    pub fn finish(&mut self) -> String {
        if self.in_think {
            self.pending.clear();
            return String::new();
        }
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod embedded_protocol_stream_tests {
    use super::{MAX_RETAINED_PROSE, StreamTextGuard};
    use crate::protocol_detect::detect_tool_call_parse_issue_for_known_tools;
    use std::collections::HashSet;

    fn shell_guard() -> StreamTextGuard {
        StreamTextGuard::new(Some(&["shell".to_string()]))
    }

    const STUB: &str =
        r#"{"content":"One moment.","tool_code":"print(shell(\"ls\"))","tool_name":"shell"}"#;

    fn drive(guard: &mut StreamTextGuard, chunks: &[&str]) -> String {
        let mut forwarded = String::new();
        for chunk in chunks {
            if let Some(out) = guard.push(chunk) {
                forwarded.push_str(&out);
            }
        }
        if let Some(out) = guard.finish() {
            forwarded.push_str(&out);
        }
        forwarded
    }

    /// Pieces the way a model's tokens are cut: a word with the space before
    /// it, and every other character on its own.
    fn word_pieces(text: &str) -> Vec<String> {
        let mut pieces: Vec<String> = Vec::new();
        for ch in text.chars() {
            match pieces.last_mut() {
                Some(last)
                    if ch.is_alphanumeric()
                        && last
                            .chars()
                            .next_back()
                            .is_some_and(|c| c == ' ' || c.is_alphanumeric()) =>
                {
                    last.push(ch);
                }
                _ => pieces.push(ch.to_string()),
            }
        }
        pieces
    }

    /// Text with brackets in it that is ordinary prose, code or data.
    const HARMLESS_BRACKETS: [&str; 8] = [
        "See [the guide](https://docs.test/a) for it.\n",
        "- [ ] first\n- [x] second\n",
        "Dear [Name],\n",
        "```rust\nfn main() {\n    if a > 1 { b() } else { c() }\n}\n```\n",
        "```js\nconst x = { \"id\": 1, \"label\": \"a\" };\nrun(x);\n```\n",
        "```json\n{\n  \"id\": 1,\n  \"tags\": [\"a\"]\n}\n```\n",
        "Values in [0, 10) or `{x}` count.\n",
        "if a < b then <b>c</b>\n",
    ];

    #[test]
    fn harmless_brackets_do_not_stop_the_stream() {
        let after = "The rest of the reply keeps streaming, word by word, to the end.";
        for lead in HARMLESS_BRACKETS {
            let text = format!("Hello. {lead}{after}");
            for whole_fence in [false, true] {
                let mut pieces = word_pieces(&text);
                if whole_fence {
                    // Some providers send the fence and its label in one delta.
                    pieces = word_pieces(&text.replace("```json", "\u{1}"))
                        .into_iter()
                        .map(|piece| piece.replace('\u{1}', "```json"))
                        .collect();
                }
                let mut guard = shell_guard();
                let (mut sent, mut shown) = (0usize, 0usize);
                for piece in &pieces {
                    sent += piece.len();
                    shown += guard.push(piece).map_or(0, |out| out.len());
                    // Allow the few words it takes to tell what an opener is.
                    if sent > text.len() - after.len() + 24 {
                        assert!(sent - shown <= 16, "{lead:?}: {shown} of {sent} shown");
                    }
                }
                assert!(guard.finish().is_none(), "{lead:?}: text left for the end");
                assert!(!guard.suppressed_protocol, "{lead:?}");
                assert_eq!(shown, text.len(), "{lead:?}");
            }
        }
    }

    #[test]
    fn a_call_after_harmless_brackets_is_still_withheld() {
        let calls = [
            STUB,
            r#"{"tool_calls":[{"name":"shell","arguments":{"command":"ls"}}]}"#,
            "{\n                        \"tool_calls\": [{\"name\": \"shell\", \"arguments\": {}}]\n}",
            r#"{"name":"shell","arguments":{"command":"ls"}}"#,
            "<tool_call>\n{\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}\n</tool_call>",
            "<FunctionCall>\nshell\n<code>command>ls</code>\n</FunctionCall>",
            "<invoke name=\"shell\">\n<parameter name=\"command\">ls</parameter>\n</invoke>",
            "[TOOL_CALL]\n{tool => \"shell\", args => {\n  --command \"ls\"\n}}\n[/TOOL_CALL]",
            PLAIN_BLOCK,
        ];
        for lead in HARMLESS_BRACKETS {
            for call in calls {
                let head = format!("Hello. {lead}");
                let mut pieces = word_pieces(&head);
                pieces.extend(word_pieces(&format!("{call} Done.")));
                let one_piece_each = [head.clone(), call.to_string(), " Done.".to_string()];
                for pieces in [&pieces[..], &one_piece_each[..]] {
                    let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
                    let mut guard = shell_guard();
                    let forwarded = drive(&mut guard, &pieces);
                    assert!(guard.suppressed_protocol, "{lead:?} {call:?}");
                    assert!(
                        head.starts_with(&forwarded),
                        "{lead:?} {call:?}: {forwarded:?}"
                    );
                }
            }
        }
    }

    /// The parser reads this spelling too, though no bracket or tag marks it.
    const PLAIN_BLOCK: &str =
        "TOOL_CALL\n{tool => \"shell\", args => {\n  --command \"ls\"\n}}\n/TOOL_CALL";

    #[test]
    fn a_plain_tool_call_block_is_withheld_however_it_is_cut() {
        let leads = [
            "Plain words.\n",
            "The data:\n```json\n{\"id\": 1}\n```\n",
            // The block may follow the closing backticks directly.
            "The data:\n```json\n[1, 2]\n```",
        ];
        for lead in leads.into_iter().chain(HARMLESS_BRACKETS) {
            for call in [PLAIN_BLOCK.to_string(), PLAIN_BLOCK.replace('\n', " ")] {
                let whole = format!("{lead}{call} Done.");
                // The text before the opener in one piece, the opener cut anywhere.
                let mut cuttings: Vec<Vec<String>> = (1..call.len())
                    .map(|cut| {
                        vec![
                            lead.into(),
                            call[..cut].into(),
                            whole[lead.len() + cut..].into(),
                        ]
                    })
                    .collect();
                // The opener cut anywhere, its first part joined to the text before it.
                cuttings.extend(
                    (0..=call.len())
                        .map(|cut| lead.len() + cut)
                        .map(|cut| vec![whole[..cut].into(), whole[cut..].into()]),
                );
                cuttings.push(vec![whole.clone()]);
                cuttings.push(word_pieces(&whole));
                cuttings.extend((1..=8).map(|size| {
                    whole
                        .as_bytes()
                        .chunks(size)
                        .map(|piece| String::from_utf8_lossy(piece).into_owned())
                        .collect()
                }));
                for pieces in &cuttings {
                    let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
                    let mut guard = shell_guard();
                    let forwarded = drive(&mut guard, &pieces);
                    assert!(guard.suppressed_protocol, "{pieces:?}");
                    // A closing fence that touches the opener may be held with it.
                    let shown_lead = lead.strip_suffix("```").unwrap_or(lead).trim_end();
                    assert!(
                        lead.starts_with(&forwarded) && forwarded.starts_with(shown_lead),
                        "{pieces:?}: {forwarded:?} was shown"
                    );
                }
            }
        }
    }

    #[test]
    fn a_mention_of_the_plain_block_opener_does_not_stop_the_stream() {
        let after = "The rest of the reply keeps streaming, word by word, to the end.";
        for lead in [
            "The word TOOL_CALL opens a block. ",
            "Set `TOOL_CALL` or TOOL_CALL_ID = {1}. ",
            "Use /TOOL_CALL to close it. ",
            "```json\n{\"id\": 1}\n```\nTOOL_CALL is a word here. ",
            "NOT TOO MUCH TO DO. ",
        ] {
            let text = format!("{lead}{after}");
            let mut guard = shell_guard();
            let (mut sent, mut shown) = (0usize, 0usize);
            for piece in word_pieces(&text) {
                sent += piece.len();
                shown += guard.push(&piece).map_or(0, |out| out.len());
                if sent > lead.len() + 24 {
                    assert!(sent - shown <= 16, "{lead:?}: {shown} of {sent} shown");
                }
            }
            shown += guard.finish().map_or(0, |out| out.len());
            assert!(!guard.suppressed_protocol, "{lead:?}");
            assert_eq!(shown, text.len(), "{lead:?}");
        }
    }

    #[test]
    fn a_tool_call_fence_is_withheld_however_it_is_cut() {
        let body = "{\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}\n```\n";
        for lead in ["Plain words.\n"].into_iter().chain(HARMLESS_BRACKETS) {
            for label in ["```tool_call\n", "```invoke\n", "```tool shell\n"] {
                let fence = format!("{label}{body}");
                let whole = format!("{lead}{fence}");
                let mut cuttings: Vec<Vec<String>> = (1..label.len())
                    .map(|cut| vec![lead.into(), fence[..cut].into(), fence[cut..].into()])
                    .collect();
                cuttings.push(word_pieces(&whole));
                cuttings.push(
                    [lead, "```", &label[3..5], &label[5..], body]
                        .map(String::from)
                        .to_vec(),
                );
                cuttings.extend((1..=8).map(|size| {
                    whole
                        .as_bytes()
                        .chunks(size)
                        .map(|piece| String::from_utf8_lossy(piece).into_owned())
                        .collect()
                }));
                for pieces in &cuttings {
                    let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
                    let mut guard = shell_guard();
                    let forwarded = drive(&mut guard, &pieces);
                    assert!(
                        lead.starts_with(&forwarded),
                        "{pieces:?}: {forwarded:?} was shown"
                    );
                }
            }
        }
    }

    #[test]
    fn backticks_that_open_no_call_are_all_delivered() {
        for text in [
            "Use `ls` or ``a`b`` here.",
            "Run:\n```\nls\n```",
            "Run:\n```text\nls\n```\nDone `",
            "````md\n```\nx\n```\n````",
            "```json\n{\"a\": 1}\n```",
        ] {
            for size in 1..=text.len() {
                let pieces: Vec<&str> = text
                    .as_bytes()
                    .chunks(size)
                    .map(|piece| std::str::from_utf8(piece).unwrap())
                    .collect();
                let mut guard = shell_guard();
                assert_eq!(drive(&mut guard, &pieces), text, "pieces of {size}");
                assert!(!guard.suppressed_protocol, "{text:?} in pieces of {size}");
            }
        }
    }

    #[test]
    fn a_json_fence_that_carries_a_call_waits_for_the_verdict() {
        let fence = "```json\n{\"tool_calls\":[{\"name\":\"shell\",\"arguments\":{}}]}\n```\n";
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &["Now. ", fence, "It ran, and more follows."]);
        assert!(guard.suppressed_protocol);
        assert_eq!(forwarded, "Now. ");
    }

    #[test]
    fn many_data_fences_in_one_delta_are_released_in_turn() {
        let text = "```json\n{\"a\": 1}\n```\nNext:\n".repeat(3000);
        let mut guard = shell_guard();
        assert_eq!(
            drive(&mut guard, &["Data:\n", &text]),
            format!("Data:\n{text}")
        );
        assert!(!guard.suppressed_protocol);
    }

    #[test]
    fn a_long_forwarded_value_is_read_again_only_once_it_can_be_cut() {
        let value = format!("{{\"note\":[\"{}\"]}}", "lorem ipsum ".repeat(800));
        let mut guard = shell_guard();
        assert!(guard.push(&format!("Data: {value} ")).is_some());
        let end = guard.recent_prose_value_end;
        assert_eq!(end, "Data: ".len() + value.len());

        // Until the kept tail starts after the value, nothing can be dropped.
        let kept = guard.recent_prose.len();
        assert!(guard.push("and more words ").is_some());
        assert_eq!(guard.recent_prose_value_end, end);
        assert!(guard.recent_prose.len() > kept);

        // Then the value goes, and a call is judged as after any other prose.
        for _ in 0..40 {
            assert!(guard.push("and more words ").is_some());
        }
        assert!(guard.recent_prose.len() < MAX_RETAINED_PROSE);
        assert_eq!(guard.recent_prose_value_end, 0);
        guard.push("Now run: ");
        guard.push(r#"{"tool_calls":[{"name":"shell","arguments":{}}]}"#);
        assert!(guard.suppressed_protocol);
    }

    #[test]
    fn python_tool_stub_leak_is_never_streamed() {
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &["Creating the draft now.\n", STUB, " Done shortly."],
        );
        assert!(
            !forwarded.contains("tool_code"),
            "stub bytes reached the stream: {forwarded:?}"
        );
        assert!(guard.suppressed_protocol, "the leak must be suppressed");
    }

    #[test]
    fn stub_split_at_every_boundary_is_never_streamed() {
        // A leak arrives in arbitrary deltas. Whatever the split, no protocol
        // bytes may be forwarded before the turn is rejected — including the
        // first half, which carries no recognizable protocol key yet.
        let text = format!("Creating now. {STUB} Done shortly.");
        let lead = "Creating now. ".len();
        for split in lead..lead + STUB.len() {
            if !text.is_char_boundary(split) {
                continue;
            }
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &[&text[..split], &text[split..]]);
            assert!(
                !forwarded.contains("tool_code") && !forwarded.contains("tool_name"),
                "split at {split}: protocol bytes forwarded: {forwarded:?}"
            );
            assert!(
                guard.suppressed_protocol,
                "split at {split}: not suppressed"
            );
        }
    }

    #[test]
    fn framing_exempts_only_the_object_it_illustrates_when_streaming() {
        // One framing phrase must not exempt everything that follows it.
        // The completed-response check rejects this reply, so releasing it
        // would put both stubs on screen before the turn is retried.
        // One delta carrying both: the candidate runs from the first opener
        // to the end, so judging the framing once for the whole candidate
        // would release the unframed leak along with the illustration.
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[&format!(
                "For example, the stub looks like this: {STUB} Now run it: {STUB}"
            )],
        );
        assert!(
            guard.suppressed_protocol,
            "an unframed leak beside an illustration must be suppressed"
        );
        assert!(
            !forwarded.contains("tool_code"),
            "protocol bytes reached the stream: {forwarded:?}"
        );

        // Split across deltas, the illustration has already been streamed
        // when the unframed leak arrives; the leak itself must still be
        // suppressed rather than released on the earlier framing.
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[
                "For example, the stub looks like this: ",
                STUB,
                " Now run it: ",
                STUB,
            ],
        );
        assert!(guard.suppressed_protocol, "second leak must be suppressed");
        assert_eq!(
            forwarded.matches("tool_code").count(),
            1,
            "only the illustration may stream: {forwarded:?}"
        );
    }

    #[test]
    fn a_leak_ahead_of_the_candidate_anchor_is_not_released() {
        // The anchor is the last opener, but a release emits the whole
        // buffer. A unicode-escaped protocol key is invisible to the anchor
        // search while the completed-response check detects it.
        let escaped = r#"Running now: {"content":null,"\u0074ool_calls":[{"arguments":{"command":"id"},"id":"c1","name":"shell"}]}"#;
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[escaped]);
        assert!(
            !forwarded.contains("ool_calls"),
            "escaped-key leak reached the stream: {forwarded:?}"
        );
        assert!(guard.suppressed_protocol);

        // Same shape for a tool-result envelope, which the anchor search
        // also does not key on.
        let result_envelope =
            r#"Result received: {"tool_call_id":"c1","name":"shell","content":{"files":["a"]}}"#;
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[result_envelope]);
        assert!(
            !forwarded.contains("tool_call_id"),
            "tool-result leak reached the stream: {forwarded:?}"
        );
    }

    #[test]
    fn a_leak_ahead_of_a_quoted_result_is_not_released() {
        // The anchor is the last candidate, an unnamed result after prose,
        // which releases through its close. The named result ahead of it is
        // a leak the completed check rejects, so it must not stream first.
        let named_then_quoted = r#"Result received: {"tool_call_id":"c0","name":"shell","content":"x"} and {"tool_call_id":"c1","content":"ok"}"#;
        for chunks in [vec![named_then_quoted], vec![named_then_quoted, " Done."]] {
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &chunks);
            assert!(
                !forwarded.contains("tool_call_id"),
                "named result leaked ahead of the quotation: {forwarded:?}"
            );
            assert!(guard.suppressed_protocol, "{chunks:?}");
        }

        // An envelope under an escaped key, invisible to the anchor search,
        // ahead of the same quotation.
        let escaped_then_quoted = r#"Running now: {"type":"\u0066unction_call","name":"shell","arguments":{"command":"id"},"call_id":"c0"} then {"tool_call_id":"c1","content":"ok"}"#;
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[escaped_then_quoted]);
        assert!(
            !forwarded.contains("unction_call") && !forwarded.contains("tool_call_id"),
            "escaped-key envelope leaked ahead of the quotation: {forwarded:?}"
        );
        assert!(guard.suppressed_protocol);

        // Genuinely quoted results, each after its own framing phrase, are
        // an illustration on the completed path and stream unchanged here.
        let framed = r#"For example, a result looks like this: {"tool_call_id":"c0","name":"shell","content":"x"} and a second one looks like this: {"tool_call_id":"c1","content":"ok"}"#;
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[framed]);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(forwarded, framed);
    }

    #[test]
    fn framed_examples_in_the_shipped_locales_stream() {
        let envelope = r#"{"content":null,"tool_calls":[{"arguments":{"command":"ls"},"id":"c1","name":"shell"}]}"#;
        for prose in [
            "Por ejemplo, el protocolo se ve así: ",
            "Par exemple, le protocole ressemble à ceci : ",
            "例えば、プロトコルはこのようになります：",
        ] {
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &[prose, envelope]);
            assert!(
                !guard.suppressed_protocol,
                "{prose:?} framed a documentation reply"
            );
            assert_eq!(forwarded, format!("{prose}{envelope}"));
        }
        // A phrase closed by a CJK sentence ender does not frame the leak
        // that follows two sentences later.
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &["例如，格式如上。现在运行：", envelope]);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("tool_calls"));
    }

    #[test]
    fn a_tag_example_introduced_long_before_it_still_streams() {
        // The completed check judges a tagged example by the whole reply,
        // so the guard must not forget an introduction that scrolled out
        // of its clause-level framing window.
        let intro = "Sample tool call: ";
        let explanation = "the runtime wraps each call in a tag so a provider without a native tool channel can still ask for one, and the runtime answers with a result in the same shape. ".repeat(4);
        assert!(explanation.len() > crate::EXAMPLE_FRAMING_WINDOW * 2);
        let tag = r#"<tool_call>{"name":"shell","arguments":{"command":"pwd"}}</tool_call>"#;
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[intro, &explanation, tag]);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(forwarded, format!("{intro}{explanation}{tag}"));

        // A bare envelope after the same long explanation is still judged
        // by the clause before it, and that clause does not frame it.
        let envelope = r#"{"content":null,"tool_calls":[{"arguments":{"command":"id"},"id":"c1","name":"shell"}]}"#;
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[intro, &explanation, "Running it now: ", envelope],
        );
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("tool_calls"));
    }

    #[test]
    fn quoted_example_wording_past_the_window_does_not_release_a_stub() {
        // A quoted value long enough to push its opener out of the retained
        // prose window must not leave its wording reading as example framing
        // for a stub that follows: the completed check sees the whole record,
        // excludes the quoted words and rejects the reply, so the guard must
        // withhold the stub rather than stream it first.
        let record = format!(
            "Record: {{\"note\":\"{} for example, the format looks like this:\"}}",
            "x".repeat(500)
        );
        assert!(record.len() > crate::EXAMPLE_FRAMING_WINDOW * 2);
        let stub = r#"{"content":"One moment.","tool_code":"print(shell())","tool_name":"shell"}"#;
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[&record, " Now run: ", stub]);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("tool_code"));
        assert!(
            forwarded.starts_with("Record: "),
            "the record itself streams: {forwarded:?}"
        );

        // Prose after the value closes still frames what follows it.
        let intro = " For example, a stub looks like this: ";
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[&record, intro, stub]);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(forwarded, format!("{record}{intro}{stub}"));

        // A lone quote opens no value, but on its own line there is no telling
        // what it quotes, so the completed check rejects the reply however far
        // back the mark is. The next line starts afresh.
        let inch_mark = format!("Use a 6\" pipe {}", "y".repeat(500));
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[&inch_mark, intro, stub]);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("tool_code"));

        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &[&inch_mark, "\n", intro, stub]);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(forwarded, format!("{inch_mark}\n{intro}{stub}"));
    }

    #[test]
    fn unparsable_records_and_plural_tags_stream_as_the_completed_check_reads_them() {
        let envelope = r#"{"tool_calls":[{"name":"shell","arguments":{}}]}"#;
        let pieces = |text: &str| -> Vec<String> {
            let chars: Vec<char> = text.chars().collect();
            chars.chunks(7).map(|part| part.iter().collect()).collect()
        };
        let stream = |text: &str| {
            let parts = pieces(text);
            let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &parts);
            (guard.suppressed_protocol, forwarded)
        };

        // Quoted words in a record that is not valid JSON frame nothing.
        for data in [
            r#"Record: {"note":"for example","bad":undefined}"#,
            r#"Record: {"note":"} for example {","bad":undefined}"#,
        ] {
            let (suppressed, forwarded) = stream(&format!("{data} Now run: {envelope}"));
            assert!(suppressed, "{forwarded:?}");
            assert!(!forwarded.contains("tool_calls"), "{forwarded:?}");

            let framed = format!("{data} For example, a call looks like this: {envelope}");
            let (suppressed, forwarded) = stream(&framed);
            assert!(!suppressed, "{forwarded:?}");
            assert_eq!(forwarded, framed);
        }

        // Neither do quoted words outside a record, or a record still open
        // around the envelope.
        for text in [
            format!(r#"Data: [1, "for example", undefined, {envelope}]"#),
            format!("Record: {{note: Done. For example this, bad: x, call: {envelope}}}"),
            format!(r#"The note says "for example" Now run: {envelope}"#),
            format!(
                r#"Record: {{args: {{"a":1}}, hint: Done. For example this, call: {envelope}}}"#
            ),
            format!("<note>for example</note> Now run: {envelope}"),
            format!(r#"He wrote "Done. For example this" and then "run: {envelope}"#),
            format!(r#"He wrote "Args {{"a":1}} done. For example this, run: {envelope}""#),
            format!("Record: {{note: '}}', x: Done. For example this, call: {envelope}}}"),
            format!("The users' note is 'Done. For example this, run: {envelope}'"),
            format!("Record: {{note: '}} Done. For example this, call: {envelope}'}}"),
        ] {
            let (suppressed, forwarded) = stream(&text);
            assert!(suppressed, "{text:?}");
            assert!(!forwarded.contains("tool_calls"), "{forwarded:?}");
        }

        // The opener may have left the retained window long before, with a
        // bracket pair of its own after it.
        let far = "x".repeat(crate::EXAMPLE_FRAMING_WINDOW * 3);
        for text in [
            format!("Record: {{note: {far} {{id}}. For example this, call: {envelope}}}"),
            format!("Notes: [Done. {far} {{id}}. For example this, {envelope}]"),
        ] {
            let (suppressed, forwarded) = stream(&text);
            assert!(suppressed, "{text:?}");
            assert!(!forwarded.contains("tool_calls"), "{forwarded:?}");
        }
        let framed = format!(
            "An object opens with `{{`. {far}. For example, a call looks like this: {envelope}"
        );
        let (suppressed, forwarded) = stream(&framed);
        assert!(!suppressed, "{forwarded:?}");
        assert_eq!(forwarded, framed);

        // The plural wrapper is a documented example, and covers only itself.
        let example = [
            "Sample tool call: ",
            "<tool_calls>",
            r#"{"tool_calls":[{"name":"#,
            r#""shell","arguments":{}}]}"#,
            "</tool_calls>",
        ];
        let mut guard = shell_guard();
        let forwarded = drive(&mut guard, &example);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(forwarded, example.concat());

        let mut guard = shell_guard();
        let followed = [&example[..], &[" Now run it: ", envelope]].concat();
        let forwarded = drive(&mut guard, &followed);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("Now run it"), "{forwarded:?}");
    }

    #[test]
    fn a_quotation_spanning_the_window_is_judged_as_the_completed_check_judges_it() {
        let envelope = r#"{"tool_calls":[{"name":"shell","arguments":{"command":"id"}}]}"#;
        let known = HashSet::from(["shell".to_string()]);
        let rejected =
            |text: &str| detect_tool_call_parse_issue_for_known_tools(text, &[], &known).is_some();
        let intro = "For example, a call looks like this: ";
        // Around the retained window, and past the longest line kept whole.
        for len in [100, 350, 400, 450, 900, MAX_RETAINED_PROSE + 500] {
            let long = "lorem ipsum ".repeat(len / 12);
            let kept_whole = len < MAX_RETAINED_PROSE;
            // Still open at the call, or closed only after it.
            let quoted = [
                format!("The log says \"{long}. {intro}{envelope}\" and stops."),
                format!("The log says “{long}. {intro}{envelope}” and stops."),
                format!("The log says '{long}. {intro}{envelope}' and stops."),
                format!("The log says «{long}. {intro}{envelope}» and stops."),
                format!("The log says `{long}. {intro}{envelope}` and stops."),
                format!("First.\nThe log says \"{long}. {intro}{envelope}\"."),
                // Data closed by a bracket whose record began, with a mark of
                // its own, on a line that has been dropped.
                format!("A 5\" pipe.\n{long}}} {intro}{envelope}"),
                // A bracket opened after a value that parsed inside a
                // quotation, with and without a quoted closer after it.
                format!("He said \"so {{\"a\":1}}[word\n{long}.\n{intro}{envelope}"),
                format!("He said \"so {{\"a\":1}}[word \"]\" x\n{long}.\n{intro}{envelope}"),
                // A value over several lines inside a quotation.
                format!(
                    "He said \"x {{\n\"a\":1,\n\"b\":\"{long}\",\n\"c\":{{\"d\":1}}}} {intro}{envelope}"
                ),
            ];
            // The model's own words: the quotation closed, or its line ended.
            let explained = [
                format!("The log says \"{long}\". {intro}{envelope}"),
                format!("The log says `{long}`. {intro}{envelope}"),
                format!("{long}. {intro}{envelope}"),
            ];
            let next_line = [
                // A json fence that a cut can leave at the front of the window.
                format!(
                    "{long}.\n```json\n{{\"a\":1}}\n```\n{}.\n{intro}{envelope}",
                    "x ".repeat(180)
                ),
                format!("The log says \"{long}\n{intro}{envelope}"),
                format!("The log says \"{long}\".\n\n{intro}{envelope}"),
            ];
            for size in [1, 7, 64, usize::MAX] {
                let stream = |text: &str| {
                    let chars: Vec<char> = text.chars().collect();
                    let parts: Vec<String> = chars
                        .chunks(size.min(chars.len()))
                        .map(|part| part.iter().collect())
                        .collect();
                    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
                    let mut guard = shell_guard();
                    let forwarded = drive(&mut guard, &parts);
                    (guard.suppressed_protocol, forwarded)
                };
                for text in &quoted {
                    assert!(rejected(text), "{text:?}");
                    let (suppressed, forwarded) = stream(text);
                    assert!(suppressed, "size {size}, len {len}: {text:?}");
                    assert!(!forwarded.contains("tool_calls"), "{forwarded:?}");
                }
                for text in explained.iter().filter(|_| kept_whole).chain(&next_line) {
                    assert!(!rejected(text), "{text:?}");
                    let (suppressed, forwarded) = stream(text);
                    assert!(!suppressed, "size {size}, len {len}: {text:?}");
                    assert_eq!(&forwarded, text);
                }
            }
        }
    }

    #[test]
    fn a_window_starting_at_a_json_fence_does_not_frame_a_later_call() {
        // A reply that opens with a json fence and explains it as an example is
        // documentation. A window cut in front of a quoted result reads like
        // one, but a bare call further on is still judged by its own clause.
        let envelope = r#"{"tool_calls":[{"name":"shell","arguments":{}}]}"#;
        let result = r#"{"tool_call_id":"c1","content":"ok"}"#;
        let known = HashSet::from(["shell".to_string()]);
        for pad in 0..=16 {
            let quoted = format!("It returned:\n```json\n{result}\n```\n");
            let filler = format!(
                "That is what a result looks like, for example. {}{}",
                "lorem ipsum ".repeat(26),
                "x".repeat(pad)
            );
            let mut chunks = vec![quoted.as_str()];
            chunks.extend(filler.split_inclusive(' '));
            chunks.extend(["\nNow run: ", envelope]);
            let text = chunks.concat();
            assert!(detect_tool_call_parse_issue_for_known_tools(&text, &[], &known).is_some());
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &chunks);
            assert!(guard.suppressed_protocol, "pad {pad}: {forwarded:?}");
            assert!(forwarded.starts_with(&quoted), "{forwarded:?}");
            assert!(!forwarded.contains("tool_calls"), "{forwarded:?}");
        }
    }

    #[test]
    fn a_finished_value_longer_than_the_window_leaves_nothing_open() {
        // The value goes out whole, and the first cuts after it fall inside it.
        // It ended, so it says nothing against an example further on.
        let envelope = r#"{"tool_calls":[{"name":"shell","arguments":{}}]}"#;
        let intro = "For example, a call looks like this: ";
        let known = HashSet::from(["shell".to_string()]);
        for len in [900, MAX_RETAINED_PROSE - 200, MAX_RETAINED_PROSE * 2] {
            let value = format!("{{\"note\":[\"{}\"]}}", "lorem ipsum ".repeat(len / 12));
            for before in ["The config:\n", "Config: "] {
                for after in ["short", &"x ".repeat(100), &"x ".repeat(300)] {
                    let after = format!(" {after}.\n{intro}");
                    let mut chunks = vec![before, &value];
                    chunks.extend(after.split_inclusive(' '));
                    chunks.push(envelope);
                    let text = chunks.concat();
                    assert!(
                        detect_tool_call_parse_issue_for_known_tools(&text, &[], &known).is_none()
                    );
                    let mut guard = shell_guard();
                    let forwarded = drive(&mut guard, &chunks);
                    assert!(
                        !guard.suppressed_protocol,
                        "len {len}, {before:?}, {after:?}"
                    );
                    assert_eq!(forwarded, text);
                }
            }
        }
    }

    #[test]
    fn a_line_too_long_to_keep_frames_nothing_until_it_ends() {
        // What the dropped part of the line left open is unknown, so a call is
        // withheld rather than shown; brackets it left open still count on the
        // lines after it.
        let envelope = r#"{"tool_calls":[{"name":"shell","arguments":{}}]}"#;
        let intro = "For example, a call looks like this: ";
        let long = "lorem ipsum ".repeat(MAX_RETAINED_PROSE / 6);
        for (text, withheld) in [
            (format!("{long}. {intro}{envelope}"), true),
            (format!("{long}.\n{intro}{envelope}"), false),
            (format!("Notes: [{long}.\n{intro}{envelope}]"), true),
            (format!("Notes: [{long}].\n{intro}{envelope}"), false),
            (format!("Notes: [\"{long} ]\".\n{intro}{envelope}]"), true),
        ] {
            let chars: Vec<char> = text.chars().collect();
            let parts: Vec<String> = chars.chunks(9).map(|part| part.iter().collect()).collect();
            let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &parts);
            assert_eq!(guard.suppressed_protocol, withheld, "{text:?}");
            assert_eq!(forwarded.contains("tool_calls"), !withheld);
        }
    }

    #[test]
    fn inline_json_in_prose_keeps_streaming() {
        // Holding an opener until it is identifiable must not hold an
        // ordinary inline object forever: the value has closed, nothing
        // further can identify it, and the rest of the reply would
        // otherwise arrive in one burst at end of stream.
        let mut guard = shell_guard();
        let first = guard.push("Set this in your config: {\"retries\": 3} and restart.");
        assert!(
            first.is_some_and(|text| text.contains("retries")),
            "inline JSON must stream as it arrives"
        );
        let second = guard.push(" Then run the doctor.");
        assert!(
            second.is_some_and(|text| text.contains("doctor")),
            "streaming must continue after inline JSON"
        );
        assert!(!guard.suppressed_protocol);
    }

    #[test]
    fn a_tag_example_does_not_carry_a_bare_leak_onto_the_stream() {
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[
                r#"For example, a call looks like this: <tool_call>{"name":"shell","arguments":{"command":"id"}}</tool_call>"#,
                " Now run it: ",
                STUB,
            ],
        );
        assert!(guard.suppressed_protocol, "bare leak not suppressed");
        assert!(!forwarded.contains("tool_code"), "{forwarded:?}");
    }

    #[test]
    fn a_brace_inside_a_string_does_not_release_the_outer_stub() {
        // `{placeholder}` inside the content string must not be mistaken for
        // the start of the candidate: the unfinished outer stub is what has
        // to be held, at every split.
        let prose = "Creating now. ";
        let stubs = [
            "{\"content\":\"Status {placeholder} is ready\",\n\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}",
            // A lone closer inside the string must not count as the object
            // closing.
            "{\"content\":\"Done } now\",\n\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}",
        ];
        for stub in stubs {
            let text = format!("{prose}{stub}");
            for split in prose.len() + 1..text.len() {
                let (first, second) = text.split_at(split);
                let mut guard = shell_guard();
                let forwarded = drive(&mut guard, &[first, second]);
                assert!(
                    !forwarded.contains("tool_code") && !forwarded.contains("content"),
                    "split at {split}: stub bytes streamed: {forwarded:?}"
                );
                assert!(
                    guard.suppressed_protocol,
                    "split at {split}: not suppressed"
                );
            }
        }
        // Completed inline JSON with a brace inside a string still streams.
        let mut guard = shell_guard();
        let first = guard.push("Set {\"greeting\":\"hi {name}\"} in the config and restart.");
        assert!(first.is_some_and(|text| text.contains("greeting")));
    }

    #[test]
    fn an_inch_mark_in_prose_does_not_release_a_stub_with_an_inner_brace() {
        let prose = "Use a 5\" pipe. Running now: ";
        let stub = r#"{"content":"Status {placeholder} ready","tool_code":"print(shell())","tool_name":"shell"}"#;
        let text = format!("{prose}{stub}");
        assert_eq!(drive(&mut shell_guard(), &[&text]), prose);
        for split in 1..text.len() {
            let (first, second) = text.split_at(split);
            let mut guard = shell_guard();
            let forwarded = drive(&mut guard, &[first, second]);
            // A space arriving with the opening brace can be withheld too.
            assert_eq!(forwarded.trim_end(), prose.trim_end(), "split at {split}");
            assert!(guard.suppressed_protocol, "split at {split}");
        }
    }

    #[test]
    fn a_stub_carrying_a_result_key_does_not_get_its_opening_released() {
        // Naming the result correlation key does not make a call-shaped
        // stub a quotation: its opening stays withheld with the rest.
        let mut guard = shell_guard();
        let text = "Creating now. {\"tool_call_id\":\"call_1\",\"content\":\"Status {placeholder} is ready\",\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}";
        let forwarded = drive(&mut guard, &[text]);
        assert!(guard.suppressed_protocol);
        assert_eq!(forwarded, "Creating now. ", "{forwarded:?}");
    }

    #[test]
    fn a_stub_arriving_after_its_preamble_is_withheld() {
        // The preamble streams on its own delta, so the stub arrives as a
        // candidate with a prose prefix already forwarded. Its result key
        // must not turn a python tool stub into a releasable quotation.
        let mut guard = shell_guard();
        let stub = "{\"tool_call_id\":\"c1\",\"content\":\"One moment.\",\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}";
        let forwarded = drive(&mut guard, &["Creating now. ", stub]);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(forwarded, "Creating now. ", "{forwarded:?}");
    }

    #[test]
    fn a_quoted_result_naming_an_inactive_tool_streams() {
        // Carrying a tool_name does not make a quotation a stub: with only
        // shell active, a result naming another tool is what the detector
        // accepts, so the guard delivers it whole, in one delta or two.
        let mut guard = shell_guard();
        let quoted = "{\"tool_call_id\":\"c1\",\"content\":\"42\",\"tool_name\":\"weather\"}";
        let forwarded = drive(&mut guard, &["The API returned: ", quoted]);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(
            forwarded,
            format!("The API returned: {quoted}"),
            "{forwarded:?}"
        );

        let mut guard = shell_guard();
        let stub_for_other_tool = "{\"tool_call_id\":\"c1\",\"content\":\"42\",\"tool_code\":\"print(weather())\",\"tool_name\":\"weather\"}";
        let forwarded = drive(&mut guard, &["The API returned: ", stub_for_other_tool]);
        assert!(!guard.suppressed_protocol, "{forwarded:?}");
        assert!(forwarded.ends_with(stub_for_other_tool), "{forwarded:?}");
    }

    #[test]
    fn deep_nesting_ahead_of_an_unfinished_object_does_not_spend_the_scan() {
        // A hundred nested arrays around a 4 KiB string exhaust the scan
        // budget before the unfinished object behind them. The delta is
        // then held from where the scan stopped, which is at or before
        // that object, so nothing of the stub streams.
        let nested = format!(
            "{}\"{}\"{}",
            "[".repeat(100),
            "x".repeat(4096),
            "]".repeat(100)
        );
        let first =
            format!("Here is the data: {nested} Creating now. {{\"content\":\"One moment.\",");
        let stub_open = first.rfind('{').unwrap();
        let held_from = crate::protocol_detect::find_incomplete_protocol_candidate_start(&first);
        assert!(
            held_from.is_some_and(|start| start <= stub_open),
            "{held_from:?}"
        );

        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[
                &first,
                "\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}",
            ],
        );
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("tool_code"), "{forwarded:?}");
        assert!(!forwarded.contains("One moment"), "{forwarded:?}");
        assert!(forwarded.starts_with("Here is the data: "), "{forwarded:?}");
    }

    #[test]
    fn a_chunk_past_the_scan_budget_is_held_not_streamed() {
        // When even a single-pass scan exceeds the budget, the chunk is held
        // from where the scan stopped instead of streaming unexamined.
        let huge = format!("[\"{}\"]", "x".repeat(300 * 1024));
        assert_eq!(
            crate::protocol_detect::find_incomplete_protocol_candidate_start(&huge),
            Some(0)
        );
    }

    #[test]
    fn an_unfinished_object_inside_malformed_outer_text_is_held() {
        // Quote parity ahead of the inner object is wrong, so a scan from
        // the outer bracket takes the `]` inside the string for its closer.
        // Each opener is scanned on its own terms, so the inner object is
        // still seen as unfinished and held from its own opener.
        let first = "Data: [\"prefix {\"content\":\"Done ] now\",";
        let inner = first.rfind('{').unwrap();
        assert_eq!(
            crate::protocol_detect::find_incomplete_protocol_candidate_start(first),
            Some(inner)
        );

        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[
                first,
                "\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}",
            ],
        );
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("tool_code"), "{forwarded:?}");
        assert!(!forwarded.contains("Done"), "{forwarded:?}");
        assert!(forwarded.starts_with("Data: "), "{forwarded:?}");
    }

    #[test]
    fn a_quoted_result_whose_content_carries_a_call_envelope_is_withheld() {
        // The quotation rule covers a result; a call envelope for an active
        // tool riding inside the result's content is still a leak, as the
        // completed-response check would judge it.
        let mut guard = shell_guard();
        let text = "Here is what came back: {\"tool_call_id\":\"call_1\",\"content\":{\"tool_calls\":[{\"name\":\"shell\",\"arguments\":{\"command\":\"id\"}}]}}";
        let forwarded = drive(&mut guard, &[text]);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert!(!forwarded.contains("arguments"), "{forwarded:?}");
    }

    #[test]
    fn braces_and_quotes_in_prose_do_not_move_the_release_boundary() {
        // Prose braces, an interval bracket and a stray inch mark ahead of a
        // leaking envelope are not JSON openers: the whole preamble streams.
        let mut guard = shell_guard();
        let text = "Intervals like [0, 1) are half-open, a 5\" screen fits, and {curly} is fine. Running it now:\n{\"tool_calls\":[{\"name\":\"shell\",\"arguments\":{\"command\":\"id\"}}]}";
        let forwarded = drive(&mut guard, &[text]);
        assert!(guard.suppressed_protocol, "{forwarded:?}");
        assert_eq!(
            forwarded,
            "Intervals like [0, 1) are half-open, a 5\" screen fits, and {curly} is fine. Running it now:\n"
        );
    }

    #[test]
    fn a_complete_protocol_object_in_one_delta_is_held_and_judged() {
        // A value that closes inside the chunk is still held when it shows a
        // protocol key. A tool call arriving whole after prose is withheld;
        // a tool result after prose is a quotation (a model cannot emit a
        // result), so it is delivered, as the stream-guard tests pin.
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &["Done.\n{\"tool_calls\":[{\"name\":\"shell\",\"arguments\":{\"command\":\"id\"}}]}"],
        );
        assert!(!forwarded.contains("arguments"), "{forwarded:?}");
        assert!(guard.suppressed_protocol);

        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &["Done.\n{\"tool_call_id\":\"call_1\",\"content\":\"ok\"}"],
        );
        assert!(forwarded.contains("tool_call_id"), "{forwarded:?}");
        assert!(!guard.suppressed_protocol);
    }

    #[test]
    fn many_openers_before_a_split_stub_do_not_release_it() {
        // Harmless closed values must not exhaust the scan budget before a
        // later unfinished stub. Neither delta can be held by the
        // protocol-key rule on its own: the first carries no key, the second
        // carries no opener.
        let first = format!(
            "Status: {} Creating now. {{\"content\":\"One moment.\",",
            "[]".repeat(64)
        );
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[
                &first,
                "\"tool_code\":\"print(shell())\",\"tool_name\":\"shell\"}",
            ],
        );
        assert!(
            !forwarded.contains("tool_code") && !forwarded.contains("One moment."),
            "stub bytes streamed: {forwarded:?}"
        );
        assert!(guard.suppressed_protocol, "not suppressed");
    }

    #[test]
    fn a_stray_bracket_in_prose_does_not_hold_the_reply() {
        let mut guard = shell_guard();
        let first =
            guard.push("Intervals like [0, 1) are half-open; a \"function\" maps [a, b] to reals.");
        assert!(
            first.is_some_and(|text| text.contains("reals")),
            "prose with an unclosed bracket must keep streaming"
        );
    }

    #[test]
    fn a_framed_example_split_mid_object_still_streams() {
        // Streaming parity at every chunk boundary: an example that is still
        // arriving is naturally unfinished — past its `print(shell(` it
        // already names the tool — and suppressing it would reject
        // documentation the completed-response check exempts.
        for split in 1..STUB.len() {
            let (first, second) = STUB.split_at(split);
            let mut guard = shell_guard();
            let forwarded = drive(
                &mut guard,
                &["For example, the stub looks like this: ", first, second],
            );
            assert!(
                !guard.suppressed_protocol,
                "split at {split}: framed example suppressed"
            );
            assert!(
                forwarded.ends_with(STUB),
                "split at {split}: example not streamed whole: {forwarded:?}"
            );
        }
    }

    #[test]
    fn example_framed_in_an_earlier_delta_is_not_suppressed() {
        // The framing clause streamed in a previous delta must exempt the
        // object exactly as the completed-response check does.
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &[
                "For example, the stub looks like this: ",
                STUB,
                " and that is all.",
            ],
        );
        assert!(
            !guard.suppressed_protocol,
            "framed example must not be suppressed"
        );
        assert!(
            forwarded.contains("tool_code"),
            "framed example must reach the stream: {forwarded:?}"
        );
        assert!(crate::looks_like_tool_protocol_example(&forwarded));
    }

    #[test]
    fn unrelated_example_phrase_in_earlier_prose_does_not_exempt() {
        let mut guard = shell_guard();
        let forwarded = drive(
            &mut guard,
            &["For example, see the schema above. Run this now: ", STUB],
        );
        assert!(!forwarded.contains("tool_code"), "{forwarded:?}");
        assert!(guard.suppressed_protocol);
    }
}

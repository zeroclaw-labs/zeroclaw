//! Heuristics for detecting tool-protocol fragments in streamed model text.

use crate::SPECIAL_TOKEN_TOOL_CALL_OPEN;
use crate::{
    ParsedToolCall, ToolProtocolEnvelopeKind, classify_tool_protocol_envelope,
    contains_tool_protocol_tag_call, embedded_tool_protocol_envelope_mentions_known_tool,
    looks_like_malformed_tool_protocol_envelope,
    looks_like_malformed_tool_protocol_envelope_for_known_tools, looks_like_tool_protocol_envelope,
    looks_like_tool_protocol_example, tool_protocol_envelope_mentions_known_tool,
    unframed_embedded_protocol_mentions_known_tool,
};
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// The opener of a `TOOL_CALL { ... }} /TOOL_CALL` block, which the parser
/// reads with or without square brackets, in this case only.
const PLAIN_BLOCK_OPENER: &str = "TOOL_CALL";

pub fn longest_suffix_matching_prefix(text: &str, pattern: &str) -> usize {
    (1..pattern.len())
        .rev()
        .find(|&len| text.ends_with(&pattern[..len]))
        .unwrap_or(0)
}

pub fn find_embedded_protocol_candidate_start(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let mut earliest: Option<usize> = None;

    for pattern in [
        SPECIAL_TOKEN_TOOL_CALL_OPEN,
        "<tool_call",
        "<toolcall",
        "<tool-call",
        "<invoke",
        "<function",
        "```tool",
        "```invoke",
        "```json",
    ] {
        if let Some(idx) = lower.find(pattern) {
            earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
        }
    }

    // Only the brace makes the plain word an opener; prose may mention it.
    static PLAIN_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"{PLAIN_BLOCK_OPENER}\s*\{{")).expect("PLAIN_BLOCK_RE must compile")
    });
    if let Some(found) = PLAIN_BLOCK_RE.find(text) {
        let idx = found.start();
        earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
    }

    for key in [
        "\"tool_calls\"",
        "\"toolcalls\"",
        "\"function_call\"",
        "\"tool_code\"",
    ] {
        if let Some(key_idx) = lower.find(key)
            && let Some(json_start) = text[..key_idx].rfind(['{', '['])
        {
            earliest = Some(earliest.map_or(json_start, |current| current.min(json_start)));
        }
    }

    earliest
}

pub fn find_incomplete_protocol_candidate_start(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    // A tag cut short by the end of the chunk is held until the next delta
    // shows what it is.
    let partial = [
        SPECIAL_TOKEN_TOOL_CALL_OPEN,
        "<tool",
        "<invoke",
        "<function",
    ]
    .iter()
    .map(|tag| longest_suffix_matching_prefix(&lower, tag))
    .chain(
        // Backticks alone open any code block, so a fence counts once its
        // label has begun.
        ["```tool", "```invoke"]
            .iter()
            .map(|fence| longest_suffix_matching_prefix(&lower, fence))
            .filter(|&len| len > "```".len()),
    )
    .max()
    .unwrap_or(0);
    let mut earliest = (partial > 0).then_some(text.len() - partial);

    // The plain block opener waits, whole or cut short, until the text after
    // it shows whether a brace follows.
    let trimmed = text.trim_end();
    let plain = if trimmed.ends_with(PLAIN_BLOCK_OPENER) {
        Some(trimmed.len() - PLAIN_BLOCK_OPENER.len())
    } else {
        let len = longest_suffix_matching_prefix(text, PLAIN_BLOCK_OPENER);
        (len > 0).then(|| text.len() - len)
    };
    if let Some(idx) = plain {
        earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
    }

    for pattern in [
        "<tool",
        "<invoke",
        "<function",
        "```tool",
        "```invoke",
        "```json",
        "[tool_call]",
    ] {
        if let Some(idx) = lower.rfind(pattern) {
            earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
        }
    }

    // The last opener whose tail shows a protocol key is held whether or
    // not its value has closed: a complete object carrying the key (a tool
    // result, a whole envelope in one delta) is judged once held, not
    // forwarded on sight.
    for delimiter in ['{', '['] {
        if let Some(idx) = text.rfind(delimiter) {
            let tail = &lower[idx..];
            if tail.contains("\"tool") || tail.contains("\"function") || tail.contains("\"call") {
                earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
            }
        }
    }

    // A JSON value still open at the end of the chunk is held from its own
    // opener, not from the last brace: a brace inside a string value
    // (`"Status {placeholder} is ready"`) would otherwise stand in for the
    // unfinished object around it and let that object's first half stream
    // before any identifying key arrives. Only an opener that starts like
    // JSON — followed by a quoted key or another opener — or a very short
    // tail qualifies, so a stray bracket in prose (`[0, 1)`) does not hold
    // the rest of the reply. Brackets inside strings do not count toward
    // whether a value closed, and a value that has closed is left to the
    // rule above. Every opener is scanned on its own terms, with string
    // state starting fresh at that opener: malformed text ahead of it can
    // leave quote parity wrong, and a scan that trusted it would take an
    // unfinished inner object for part of a value that closed. The budget
    // bounds the bytes examined; when it runs out, the chunk is held from
    // the opener where the scan stopped, so text the scan did not examine
    // never streams.
    let mut scanned = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch != '{' && ch != '[' {
            continue;
        }
        let tail_raw = &text[idx..];
        let span = json_like_value_span(tail_raw);
        scanned += span.unwrap_or(tail_raw.len());
        if scanned > MAX_CANDIDATE_SCAN_BYTES {
            earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
            break;
        }
        if span.is_some() {
            continue;
        }
        let tail = &lower[idx..];
        let rest = tail[ch.len_utf8()..].trim_start();
        // Indentation says nothing yet about what the opener starts.
        let json_like_start = rest.is_empty()
            || rest.starts_with('"')
            || rest.starts_with('{')
            || rest.starts_with('[');
        if json_like_start || tail.len() <= 16 {
            earliest = Some(earliest.map_or(idx, |current| current.min(idx)));
            break;
        }
    }

    earliest
}

/// How many bytes one chunk may spend looking for an unfinished value, so
/// an adversarial chunk cannot make the scan quadratic. A chunk that
/// exceeds it is held from the opener where the scan stopped, never
/// streamed unexamined: deep nesting can cost the sender its streaming,
/// not the reader a pasted tool call.
const MAX_CANDIDATE_SCAN_BYTES: usize = 256 * 1024;

/// Whether cutting `text` at `boundary` would split a bracketed value that
/// closes after it, as when the opener found at `boundary` sits in a string.
pub(crate) fn splits_closed_value(text: &str, boundary: usize) -> bool {
    let mut from = 0usize;
    while let Some(offset) = text[from..boundary].find(['{', '[']) {
        let start = from + offset;
        match json_like_value_span(&text[start..]) {
            Some(span) if start + span > boundary => return true,
            Some(span) => from = start + span,
            None => from = start + 1,
        }
    }
    false
}

/// The byte length of the bracketed value starting at `text[0]`, or `None`
/// when it never closes within `text`. Brackets inside double-quoted strings
/// (with backslash escapes) do not count, so this works on partial, even
/// invalid, JSON; trailing prose after the close is expected.
fn json_like_value_span(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, byte) in text.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx + 1);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn starts_suspicious_protocol_prefix(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with('{')
        || lower.starts_with('[')
        || lower.starts_with(SPECIAL_TOKEN_TOOL_CALL_OPEN)
        || lower.starts_with("<tool")
        || lower.starts_with("<invoke")
        || lower.starts_with("<function")
        || lower.starts_with("```tool")
        || lower.starts_with("```invoke")
        || lower.starts_with("```json")
}

pub fn starts_suspicious_tag_or_fence_prefix(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    lower.starts_with("<tool")
        || lower.starts_with("<invoke")
        || lower.starts_with("<function")
        || lower.starts_with("```tool")
        || lower.starts_with("```invoke")
        || lower.starts_with("```json")
        || lower.starts_with("[tool_call]")
}

pub fn complete_non_protocol_json(text: &str, known_tool_names: &HashSet<String>) -> bool {
    let trimmed = text.trim();
    (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
        && (!looks_like_tool_protocol_envelope(trimmed)
            || !tool_protocol_envelope_mentions_known_tool(trimmed, known_tool_names))
}

pub fn complete_json_fence_protocol_state(
    text: &str,
    known_tool_names: &HashSet<String>,
) -> Option<bool> {
    let trimmed = text.trim();
    let body = json_fence_body(trimmed)?;
    Some(
        looks_like_tool_protocol_envelope(body)
            && tool_protocol_envelope_mentions_known_tool(body, known_tool_names),
    )
}

pub fn detect_internal_protocol_without_tools(response: &str) -> Option<String> {
    let trimmed = response.trim();
    if trimmed.is_empty() {
        return None;
    }
    if looks_like_tool_protocol_example(trimmed) {
        return None;
    }

    (looks_like_malformed_tool_protocol_envelope(trimmed)
        || contains_tool_protocol_tag_call(trimmed)
        || classify_tool_protocol_envelope(trimmed)
            .is_some_and(|kind| matches!(kind, ToolProtocolEnvelopeKind::TaggedToolCall))
        || (classify_tool_protocol_envelope(trimmed).is_none()
            && looks_like_tool_protocol_envelope(trimmed)))
    .then(|| {
        "response resembled an internal tool protocol envelope but no tools were enabled".into()
    })
}

pub fn detect_tool_call_parse_issue_for_known_tools(
    response: &str,
    parsed_calls: &[ParsedToolCall],
    known_tool_names: &HashSet<String>,
) -> Option<String> {
    if !parsed_calls.is_empty() {
        return None;
    }

    let trimmed = response.trim();
    if trimmed.is_empty() {
        return None;
    }

    let message = "response resembled an internal tool protocol envelope but no valid tool call could be parsed";

    // Documentation as a whole — its tag calls were not parsed — can still
    // carry a separate bare leak; one illustrated example exempts only
    // itself.
    if looks_like_tool_protocol_example(trimmed) {
        return unframed_embedded_protocol_mentions_known_tool("", trimmed, known_tool_names)
            .then(|| message.into());
    }

    if looks_like_malformed_tool_protocol_envelope_for_known_tools(trimmed, known_tool_names)
        || contains_tool_protocol_tag_call(trimmed)
    {
        return Some(message.into());
    }

    if let Some(kind) = classify_tool_protocol_envelope(trimmed) {
        return (matches!(
            kind,
            ToolProtocolEnvelopeKind::TaggedToolCall | ToolProtocolEnvelopeKind::ToolResult
        ) || tool_protocol_envelope_mentions_known_tool(trimmed, known_tool_names)
            // An inactive envelope can share its object with an active stub.
            || embedded_tool_protocol_envelope_mentions_known_tool(trimmed, known_tool_names))
        .then(|| message.into());
    }

    // A complete protocol object for a known tool embedded in the text —
    // after prose, inside other JSON, or amid malformed outer text — is
    // never executed (whether it is a leak or quoted data cannot be told
    // from text); reject and retry rather than render it.
    (looks_like_tool_protocol_envelope(trimmed)
        || embedded_tool_protocol_envelope_mentions_known_tool(trimmed, known_tool_names))
    .then(|| message.into())
}

pub fn json_fence_body(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix("```")?;
    let first_newline = rest.find('\n')?;
    let language = rest[..first_newline].trim().trim_end_matches('\r');
    if !language.eq_ignore_ascii_case("json") {
        return None;
    }

    let body_with_close = &rest[first_newline + 1..];
    let close_start = body_with_close.rfind("```")?;
    if !body_with_close[close_start + 3..].trim().is_empty() {
        return None;
    }
    Some(body_with_close[..close_start].trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_inactive_envelope_cannot_hide_an_active_stub() {
        let text = r#"{"tool_calls":[{"name":"weather","arguments":{}}],"tool_name":"shell","tool_code":"print(shell())"}"#;
        let (_, calls) = crate::parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "weather");

        // The turn discards the inactive weather call before this check.
        let shell = HashSet::from(["shell".to_string()]);
        assert!(detect_tool_call_parse_issue_for_known_tools(text, &[], &shell).is_some());

        let other = HashSet::from(["other".to_string()]);
        assert!(detect_tool_call_parse_issue_for_known_tools(text, &[], &other).is_none());

        let both = HashSet::from(["weather".to_string(), "shell".to_string()]);
        assert!(detect_tool_call_parse_issue_for_known_tools(text, &calls, &both).is_none());
    }

    #[test]
    fn completed_replies_judge_unparsable_records_and_plural_tags() {
        let shell = HashSet::from(["shell".to_string()]);
        let envelope = r#"{"tool_calls":[{"name":"shell","arguments":{}}]}"#;
        let issue = |text: &str| detect_tool_call_parse_issue_for_known_tools(text, &[], &shell);

        let record = r#"Record: {"note":"for example","bad":undefined}"#;
        assert!(issue(&format!("{record} Now run: {envelope}")).is_some());
        assert!(
            issue(&format!(
                "{record} For example, a call looks like this: {envelope}"
            ))
            .is_none()
        );

        let example = format!("Sample tool call: <tool_calls>{envelope}</tool_calls>");
        assert!(issue(&example).is_none());
        assert!(issue(&format!("{example} Now run it: {envelope}")).is_some());
    }
}

//! Head/tail truncation for tool results that preserves UTF-8 boundaries and
//! avoids bisecting `[IMAGE:...]` markers.

/// Indicates which side of a truncated string a boundary belongs to when
/// nudging it away from a half-cut `[IMAGE:...]` marker.
#[derive(Clone, Copy)]
enum TruncationSide {
    /// Boundary is the end of the kept head; nudge backward (out of the marker).
    Head,
    /// Boundary is the start of the kept tail; nudge forward (out of the marker).
    Tail,
}

fn nudge_around_image_marker(s: &str, boundary: usize, side: TruncationSide) -> usize {
    const OPEN: &str = "[IMAGE:";
    if boundary == 0 || boundary >= s.len() {
        return boundary;
    }

    // Walk forward to find the most recent `[IMAGE:` whose `[` is strictly
    // before `boundary`. Searching forward (rather than `rfind` on a prefix)
    // correctly handles the case where `boundary` itself splits the literal
    // `[IMAGE:` token.
    let Some((open_idx, _)) = s
        .match_indices(OPEN)
        .take_while(|&(open_idx, _)| open_idx < boundary)
        .last()
    else {
        return boundary;
    };

    // First `]` after the opener closes the marker (canonicalize regex
    // forbids `]` inside paths, so this is unambiguous in practice).
    // `open_idx` is a match position, so `get` never misses.
    let close_idx = match s.get(open_idx..).and_then(|rest| rest.find(']')) {
        Some(rel) => open_idx + rel,
        None => return boundary, // malformed input — leave the boundary alone
    };

    if close_idx < boundary {
        return boundary; // marker fully closed before boundary — safe
    }

    match side {
        TruncationSide::Head => open_idx,
        TruncationSide::Tail => (close_idx + 1).min(s.len()),
    }
}

/// Output plus byte-accurate measurements from one tool-result truncation.
pub struct ToolResultTruncation {
    pub output: String,
    pub original_bytes: usize,
    pub retained_bytes: usize,
    pub elided_bytes: usize,
}

impl ToolResultTruncation {
    #[must_use]
    pub fn was_truncated(&self) -> bool {
        self.elided_bytes > 0
    }
}

/// Truncate a tool result and report the loss without retaining a second copy.
#[must_use]
pub fn truncate_tool_result_with_metadata(output: &str, max_chars: usize) -> ToolResultTruncation {
    let original_bytes = output.len();
    if max_chars == 0 || output.len() <= max_chars {
        return ToolResultTruncation {
            output: output.to_string(),
            original_bytes,
            retained_bytes: original_bytes,
            elided_bytes: 0,
        };
    }
    let head_len = max_chars * 2 / 3;
    let tail_len = max_chars.saturating_sub(head_len);
    let head_end = output.floor_char_boundary(head_len);
    // ceil_char_boundary: find smallest byte index >= i on a char boundary
    let tail_start_raw = output.len().saturating_sub(tail_len);
    let tail_start = if tail_start_raw >= output.len() {
        output.len()
    } else {
        let mut pos = tail_start_raw;
        while pos < output.len() && !output.is_char_boundary(pos) {
            pos += 1;
        }
        pos
    };

    // Step boundaries away from any `[IMAGE:...]` marker they would bisect.
    // `[IMAGE:` and `]` are pure ASCII, so the adjusted indices land on
    // valid UTF-8 char boundaries.
    let head_end = nudge_around_image_marker(output, head_end, TruncationSide::Head);
    let tail_start = nudge_around_image_marker(output, tail_start, TruncationSide::Tail);

    // Every cut below is a char boundary (`floor_char_boundary`, the walk to
    // `tail_start`, or an ASCII marker edge), so the splits always succeed.
    // Were one to fail, that side would be dropped rather than over-kept.

    // Guard against overlap when max_chars is very small
    if head_end >= tail_start {
        let retained_bytes = output.floor_char_boundary(max_chars);
        let head = output
            .split_at_checked(retained_bytes)
            .map_or("", |(head, _)| head);
        return ToolResultTruncation {
            output: head.to_string(),
            original_bytes,
            retained_bytes,
            elided_bytes: original_bytes.saturating_sub(retained_bytes),
        };
    }
    let elided_bytes = tail_start - head_end;
    let retained_bytes = original_bytes - elided_bytes;
    let head = output
        .split_at_checked(head_end)
        .map_or("", |(head, _)| head);
    let tail = output
        .split_at_checked(tail_start)
        .map_or("", |(_, tail)| tail);
    ToolResultTruncation {
        output: format!("{head}\n\n[... {elided_bytes} characters truncated ...]\n\n{tail}"),
        original_bytes,
        retained_bytes,
        elided_bytes,
    }
}

#[must_use]
pub fn truncate_tool_result(output: &str, max_chars: usize) -> String {
    truncate_tool_result_with_metadata(output, max_chars).output
}

#[cfg(test)]
mod tests {
    use super::{truncate_tool_result, truncate_tool_result_with_metadata};

    #[test]
    fn truncate_tool_result_does_not_split_image_marker_at_head_boundary() {
        let path = format!("/tmp/{}.png", "a".repeat(200));
        let marker = format!("[IMAGE:{path}]");
        let output = format!("prefix-text {marker} trailing-text padding-padding");

        let truncated = truncate_tool_result(&output, 80);

        assert!(
            truncated.contains("[... ") && truncated.contains("characters truncated ...]"),
            "expected truncation marker in output, got: {truncated}"
        );
        let stripped = truncated.replace(&marker, "");
        assert!(
            !stripped.contains("[IMAGE:"),
            "half-`[IMAGE:` marker leaked into truncated output: {truncated}"
        );
    }

    #[test]
    fn truncate_tool_result_does_not_split_image_marker_at_tail_boundary() {
        let path = format!("/tmp/{}.png", "b".repeat(200));
        let marker = format!("[IMAGE:{path}]");
        let output = format!("{} preamble-content-line {marker} ending", "x".repeat(400));

        let truncated = truncate_tool_result(&output, 90);

        let stripped = truncated.replace(&marker, "");
        assert!(
            !stripped.contains("[IMAGE:") && !stripped.contains(".png]"),
            "half-`[IMAGE:` marker leaked into truncated output: {truncated}"
        );
    }

    #[test]
    fn truncate_tool_result_keeps_complete_marker_in_head() {
        let marker = "[IMAGE:/tmp/short.png]";
        let output = format!("{marker} {}", "y".repeat(500));

        let truncated = truncate_tool_result(&output, 200);

        assert!(
            truncated.starts_with(marker),
            "expected head to retain full marker, got: {truncated}"
        );
    }

    #[test]
    fn truncation_metadata_reports_byte_accurate_loss() {
        let output = format!("{}{}", "é".repeat(40), "z".repeat(80));

        let result = truncate_tool_result_with_metadata(&output, 60);

        assert!(result.was_truncated());
        assert_eq!(result.original_bytes, output.len());
        assert_eq!(result.retained_bytes + result.elided_bytes, output.len());
        assert!(result.retained_bytes <= 60);
        assert!(result.output.is_char_boundary(result.output.len()));
    }

    #[test]
    fn truncation_metadata_reports_unchanged_results() {
        let result = truncate_tool_result_with_metadata("small result", 100);

        assert!(!result.was_truncated());
        assert_eq!(result.original_bytes, 12);
        assert_eq!(result.retained_bytes, 12);
        assert_eq!(result.elided_bytes, 0);
        assert_eq!(result.output, "small result");
    }
}

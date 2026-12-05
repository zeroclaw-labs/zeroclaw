//! UTF-8-safe head/tail truncation for plain tool-result text.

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

    // Guard against overlap when max_chars is very small
    if head_end >= tail_start {
        let retained_bytes = output.floor_char_boundary(max_chars);
        return ToolResultTruncation {
            output: output[..retained_bytes].to_string(),
            original_bytes,
            retained_bytes,
            elided_bytes: original_bytes.saturating_sub(retained_bytes),
        };
    }
    let elided_bytes = tail_start - head_end;
    let retained_bytes = original_bytes - elided_bytes;
    ToolResultTruncation {
        output: format!(
            "{}\n\n[... {} characters truncated ...]\n\n{}",
            &output[..head_end],
            elided_bytes,
            &output[tail_start..]
        ),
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

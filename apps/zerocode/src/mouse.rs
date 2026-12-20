//! Reusable mouse interaction helpers for the TUI.
//! Pure geometry + timing utilities. No pane-specific logic lives here.

use std::io::{self, Write};
use std::time::Instant;

use ratatui::layout::Rect;

// ── Hit testing ──────────────────────────────────────────────────

/// Check whether `(col, row)` is inside `rect`.
pub(crate) fn in_rect(col: u16, row: u16, rect: Rect) -> bool {
    col >= rect.x && col < rect.x + rect.width && row >= rect.y && row < rect.y + rect.height
}

/// The bottom-left help indicator text shared by every pane footer.
pub(crate) const HELP_HINT: &str = " ?=help";

/// Returns `true` when `(col, row)` falls on the help hint that panes render
/// at the bottom-left of `content_area`. The clickable zone spans the hint
/// width on the area's last row, tolerant of the leading space / border cell.
pub(crate) fn help_hint_click(col: u16, row: u16, content_area: Rect) -> bool {
    use unicode_width::UnicodeWidthStr;
    if content_area.height == 0 {
        return false;
    }
    let row_y = content_area.y + content_area.height - 1;
    let hint = Rect {
        x: content_area.x,
        y: row_y,
        width: UnicodeWidthStr::width(HELP_HINT) as u16,
        height: 1,
    };
    in_rect(col, row, hint)
}

// ── List helpers ─────────────────────────────────────────────────

pub(crate) fn list_click_index(
    mouse_row: u16,
    list_area: Rect,
    scroll_offset: usize,
    item_count: usize,
) -> Option<usize> {
    // The list reserves one row at the top and bottom for its frame or insets.
    let inner_top = list_area.y + 1;
    let inner_bottom = list_area.y + list_area.height.saturating_sub(1);
    if mouse_row < inner_top || mouse_row >= inner_bottom {
        return None;
    }
    let row_in_list = (mouse_row - inner_top) as usize;
    let idx = scroll_offset + row_in_list;
    if idx < item_count { Some(idx) } else { None }
}

/// Resolve a click against the rendered list body, excluding its heading,
/// insets and rows that have scrolled out of view.
pub(crate) fn visible_list_index(
    col: u16,
    row: u16,
    inner: Rect,
    offset: usize,
    count: usize,
) -> Option<usize> {
    if !in_rect(col, row, inner) {
        return None;
    }
    let index = offset.saturating_add(usize::from(row - inner.y));
    (index < count).then_some(index)
}

/// Resolve a click inside a framed or inset panel list (`panel_area`),
/// excluding its top heading, bottom inset, left inset, and right scroll-track
/// column.
pub(crate) fn panel_list_click_index(
    col: u16,
    row: u16,
    panel_area: Rect,
    offset: usize,
    count: usize,
) -> Option<usize> {
    visible_list_index(
        col,
        row,
        panel_area.inner(ratatui::layout::Margin::new(1, 1)),
        offset,
        count,
    )
}

/// Compute a new selection index after a scroll event, clamped to
/// `[0, item_count - 1]`.
pub(crate) fn list_scroll(
    current: usize,
    item_count: usize,
    scroll_up: bool,
    amount: usize,
) -> usize {
    if item_count == 0 {
        return 0;
    }
    if scroll_up {
        current.saturating_sub(amount)
    } else {
        (current + amount).min(item_count - 1)
    }
}

// ── Tab bar helpers ──────────────────────────────────────────────

pub(crate) fn tab_click_index(
    mouse_col: u16,
    mouse_row: u16,
    tab_area: Rect,
    labels: &[&str],
    sep_width: usize,
) -> Option<usize> {
    use unicode_width::UnicodeWidthStr;
    if !in_rect(mouse_col, mouse_row, tab_area) {
        return None;
    }
    let mut x = tab_area.x as usize;
    for (i, label) in labels.iter().enumerate() {
        let w = UnicodeWidthStr::width(*label);
        if (mouse_col as usize) >= x && (mouse_col as usize) < x + w {
            return Some(i);
        }
        x += w;
        if i + 1 < labels.len() {
            x += sep_width;
        }
    }
    None
}

// ── Double-click tracker ─────────────────────────────────────────

const DOUBLE_CLICK_MS: u128 = 400;

pub(crate) struct DoubleClickTracker<T = ()> {
    last_click: Option<(u16, u16, T, Instant)>,
}

impl<T: PartialEq> DoubleClickTracker<T> {
    pub(crate) fn new() -> Self {
        Self { last_click: None }
    }

    /// Two clicks must hit the same cell and the same item. The item can
    /// change after scrolling even when the pointer has stayed still.
    pub(crate) fn click_target(&mut self, col: u16, row: u16, target: T) -> bool {
        let now = Instant::now();
        let is_double =
            self.last_click
                .as_ref()
                .is_some_and(|(last_col, last_row, last_target, last_time)| {
                    col == *last_col
                        && row == *last_row
                        && target == *last_target
                        && now.duration_since(*last_time).as_millis() < DOUBLE_CLICK_MS
                });
        self.last_click = if is_double {
            None
        } else {
            Some((col, row, target, now))
        };
        is_double
    }
}

impl DoubleClickTracker {
    pub(crate) fn click(&mut self, col: u16, row: u16) -> bool {
        self.click_target(col, row, ())
    }
}

// ── Clipboard (OSC 52) ──────────────────────────────────────────

/// Request clipboard delivery of `text` via OSC 52.
///
/// Works in most modern terminals (iTerm2, kitty, alacritty, WezTerm,
/// foot, tmux with `set-clipboard on`). Terminals that don't support
/// OSC 52 silently ignore the sequence.
#[cfg(not(test))]
pub(crate) fn copy_osc52(text: &str) -> io::Result<()> {
    let mut output = std::io::stdout().lock();
    write_osc52(&mut output, text)
}

pub(crate) fn write_osc52(output: &mut impl Write, text: &str) -> io::Result<()> {
    let encoded = base64_encode(text.as_bytes());
    // OSC 52 ; c ; <base64> BEL
    write!(output, "\x1b]52;c;{encoded}\x07")?;
    output.flush()
}

/// Minimal base64 encoder. Standard alphabet, with padding.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{help_hint_click, tab_click_index, write_osc52};
    use ratatui::layout::Rect;
    use std::io::{self, Write};

    #[test]
    fn osc52_encodes_text_for_terminal_clipboard_request() {
        let mut output = Vec::new();
        write_osc52(&mut output, "hello").unwrap();
        assert_eq!(output, b"\x1b]52;c;aGVsbG8=\x07");
    }

    #[test]
    fn osc52_propagates_write_and_flush_failures() {
        struct FailingWriter {
            fail_on_flush: bool,
        }

        impl Write for FailingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.fail_on_flush {
                    Ok(buf.len())
                } else {
                    Err(io::Error::new(io::ErrorKind::BrokenPipe, "write fixture"))
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush fixture"))
            }
        }

        for fail_on_flush in [false, true] {
            let error = write_osc52(&mut FailingWriter { fail_on_flush }, "sample").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(
                error.to_string(),
                if fail_on_flush {
                    "flush fixture"
                } else {
                    "write fixture"
                }
            );
        }
    }

    fn bar(width: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height: 1,
        }
    }

    // Regression: tab hit-testing must use display columns, not byte length.
    // CJK labels are 3 bytes but 2 columns each; byte math mapped clicks to
    // the wrong tab. "代码" renders in 4 columns.
    #[test]
    fn tab_click_index_uses_display_width_for_cjk() {
        // labels: "代码" (4 cols) │ "聊天" (4 cols), sep " │ " = 3 cols.
        // Layout: cols 0..4 = tab0, 4..7 = sep, 7..11 = tab1.
        let labels = ["代码", "聊天"];
        assert_eq!(tab_click_index(0, 0, bar(20), &labels, 3), Some(0));
        assert_eq!(tab_click_index(3, 0, bar(20), &labels, 3), Some(0));
        // Separator columns 4,5,6 hit nothing.
        assert_eq!(tab_click_index(5, 0, bar(20), &labels, 3), None);
        // Second tab starts at column 7.
        assert_eq!(tab_click_index(7, 0, bar(20), &labels, 3), Some(1));
        assert_eq!(tab_click_index(10, 0, bar(20), &labels, 3), Some(1));
    }

    #[test]
    fn tab_click_index_ascii_unchanged() {
        let labels = ["Code", "Chat"];
        // "Code" cols 0..4, sep 4..7, "Chat" cols 7..11.
        assert_eq!(tab_click_index(0, 0, bar(20), &labels, 3), Some(0));
        assert_eq!(tab_click_index(7, 0, bar(20), &labels, 3), Some(1));
        assert_eq!(tab_click_index(5, 0, bar(20), &labels, 3), None);
    }

    #[test]
    fn help_hint_click_hits_bottom_left() {
        let area = Rect {
            x: 4,
            y: 2,
            width: 40,
            height: 10,
        };
        let bottom = area.y + area.height - 1;
        assert!(help_hint_click(area.x, bottom, area), "left edge");
        assert!(help_hint_click(area.x + 5, bottom, area), "within hint");
        assert!(!help_hint_click(area.x + 20, bottom, area), "past hint");
        assert!(!help_hint_click(area.x, bottom - 1, area), "wrong row");
    }

    #[test]
    fn panel_list_click_index_excludes_insets_and_scroll_track() {
        use super::panel_list_click_index;
        let area = Rect::new(4, 2, 20, 6);
        assert_eq!(panel_list_click_index(4, 3, area, 0, 10), None);
        assert_eq!(panel_list_click_index(23, 3, area, 0, 10), None);
        assert_eq!(panel_list_click_index(5, 2, area, 0, 10), None);
        assert_eq!(panel_list_click_index(5, 7, area, 0, 10), None);
        assert_eq!(panel_list_click_index(5, 3, area, 2, 10), Some(2));
        assert_eq!(panel_list_click_index(22, 6, area, 2, 10), Some(5));
    }
}

#[derive(Debug, Clone, Default)]
pub struct HelpEntry {
    /// Keys that trigger this action, e.g. ["↑", "k"]. Rendered labels,
    /// owned so registry-derived chord labels (`Chord::display`) can be
    /// used alongside static literals.
    pub keys: Vec<String>,
    /// Human-readable description of the action.
    pub action: String,
}

impl HelpEntry {
    pub fn new<K: Into<String>>(
        keys: impl IntoIterator<Item = K>,
        action: impl Into<String>,
    ) -> Self {
        Self {
            keys: keys.into_iter().map(Into::into).collect(),
            action: action.into(),
        }
    }

    /// Convenience: single key.
    pub fn key(key: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            keys: vec![key.into()],
            action: action.into(),
        }
    }

    /// Blank spacer row.
    pub fn spacer() -> Self {
        Self {
            keys: vec![],
            action: String::new(),
        }
    }

    /// Keyless description row (no key column, just text).
    pub fn desc(action: impl Into<String>) -> Self {
        Self {
            keys: vec![],
            action: action.into(),
        }
    }

    /// Format keys as "↑ / k" etc.
    pub fn key_str(&self) -> String {
        self.keys.join(" / ")
    }
}

#[derive(Debug, Clone, Default)]
pub struct HelpNode {
    /// Short label shown as a dim section header (e.g. "Tab", "Widget"). None = no header.
    pub title: Option<String>,
    /// Prose description shown above the keybindings, soft-wrapped to modal width.
    pub description: Option<String>,
    /// Keybinding entries for this level.
    pub entries: Vec<HelpEntry>,
    /// Child nodes (tab-level, widget-level, etc.).
    pub children: Vec<HelpNode>,
}

impl HelpNode {
    /// Leaf node with just keybindings.
    pub fn entries(entries: Vec<HelpEntry>) -> Self {
        Self {
            entries,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub fn titled(title: impl Into<String>, entries: Vec<HelpEntry>) -> Self {
        Self {
            title: Some(title.into()),
            entries,
            ..Default::default()
        }
    }

    /// Consume self and append a child node, returning the modified node.
    pub fn with_child(mut self, child: HelpNode) -> Self {
        self.children.push(child);
        self
    }
}

/// Implement this on any struct that can contribute to the help modal.
pub trait HelpContext {
    fn help_context(&self) -> HelpNode;
}

// ── CtxBar ────────────────────────────────────────────────────────────────────

use ratatui::{
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

/// A one-row context-window usage bar.
/// Renders left-aligned into whatever `Rect` you hand it.
/// Returns `None` from `widget()` when there is nothing to show.
pub struct CtxBar {
    pub input_tokens: Option<u64>,
    /// Provenance of `input_tokens`, using the wire values of
    /// `zeroclaw_api::agent::TokenCountSource`. Derived counts are prefixed with
    /// `~` so they are not presented as provider-reported usage.
    pub input_tokens_source: Option<String>,
    /// Preemptive-trim budget: the point where history trimming triggers.
    pub max_tokens: Option<u64>,
    /// Model's full context window. When present it is the bar denominator, and
    /// `max_tokens` is drawn as a marker (`◆`) inside the bar. When absent the
    /// bar falls back to filling toward `max_tokens` (legacy behavior).
    pub model_window: Option<u64>,
}

impl CtxBar {
    pub fn new(
        input_tokens: Option<u64>,
        input_tokens_source: Option<String>,
        max_tokens: Option<u64>,
        model_window: Option<u64>,
    ) -> Self {
        Self {
            input_tokens,
            input_tokens_source,
            max_tokens,
            model_window,
        }
    }

    /// `~` when the displayed count is derived, otherwise a space.
    ///
    /// Both a local estimate and a calibrated mix of provider usage plus a
    /// local estimate are derived. Rendering either unmarked would present
    /// them with the same authority as a provider-reported count. A dedicated
    /// marker column keeps the derived and measured forms the same width, so
    /// turning provenance on cannot shift the rest of the status bar.
    fn approx_marker(&self) -> &'static str {
        match self.input_tokens_source.as_deref() {
            Some("estimate" | "calibrated") => "~",
            _ => " ",
        }
    }

    /// Build a `Paragraph` widget, or `None` if there is nothing to show.
    pub fn widget(&self) -> Option<Paragraph<'static>> {
        // Denominator preference: full model window, else the trim budget.
        let denom = self.model_window.or(self.max_tokens);
        let (text, pct_opt) = match (self.input_tokens, denom) {
            (Some(used), Some(total)) if total > 0 => {
                let pct = (used as f64 / total as f64 * 100.0).min(100.0);
                let bar_width: usize = 16;
                let filled = ((pct / 100.0) * bar_width as f64).round() as usize;
                let empty = bar_width.saturating_sub(filled);
                // When a distinct trim budget sits below the window, mark its
                // position in the bar so the user sees where trimming triggers.
                let marker_pos = match (self.model_window, self.max_tokens) {
                    (Some(win), Some(budget)) if win > 0 && budget > 0 && budget < win => {
                        Some(((budget as f64 / win as f64) * bar_width as f64).round() as usize)
                    }
                    _ => None,
                };
                let mut cells: Vec<char> = "\u{2588}"
                    .repeat(filled)
                    .chars()
                    .chain("\u{2591}".repeat(empty).chars())
                    .collect();
                if let Some(pos) = marker_pos
                    && let Some(cell) = cells.get_mut(pos.min(bar_width.saturating_sub(1)))
                {
                    *cell = '◆'; // trim-budget marker
                }
                let bar: String = cells.into_iter().collect();
                let approx = self.approx_marker();
                let label = format!(
                    " ctx: {approx}{:>7} / {:>7}  [{}]  {approx}{:.0}%",
                    fmt_tokens(used),
                    fmt_tokens(total),
                    bar,
                    pct,
                );
                (label, Some(pct))
            }
            (Some(used), None) => {
                let label = format!(" ctx: {}{} tokens", self.approx_marker(), fmt_tokens(used));
                (label, None)
            }
            _ => return None,
        };

        let style = match pct_opt {
            Some(p) if p >= 90.0 => crate::theme::status_error_style(),
            Some(p) if p >= 75.0 => crate::theme::warn_style(),
            _ => crate::theme::dim_style(),
        };

        Some(Paragraph::new(Line::from(Span::styled(text, style))))
    }
}

fn fmt_tokens(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

#[cfg(test)]
mod context_bar_tests {
    use super::*;
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};

    fn render(bar: CtxBar) -> String {
        let area = Rect::new(0, 0, 80, 1);
        let mut buffer = Buffer::empty(area);
        bar.widget()
            .expect("context bar should render")
            .render(area, &mut buffer);
        (0..area.width)
            .map(|x| buffer[(x, 0)].symbol())
            .collect::<String>()
    }

    #[test]
    fn model_window_is_denominator_and_budget_is_marker() {
        let rendered = render(CtxBar::new(
            Some(100_000),
            None,
            Some(180_000),
            Some(200_000),
        ));
        assert!(rendered.contains("100,000 / 200,000"));
        assert!(rendered.contains('◆'));
        assert!(rendered.contains("50%"));
    }

    #[test]
    fn missing_model_window_keeps_legacy_budget_denominator() {
        let rendered = render(CtxBar::new(Some(16_000), None, Some(32_000), None));
        assert!(rendered.contains("16,000 /  32,000"));
        assert!(!rendered.contains('◆'));
        assert!(rendered.contains("50%"));
    }

    #[test]
    fn estimated_count_renders_an_approximation_marker() {
        let rendered = render(CtxBar::new(
            Some(100_000),
            Some("estimate".to_string()),
            Some(180_000),
            Some(200_000),
        ));
        assert!(
            rendered.contains("~100,000"),
            "estimated count must be marked approximate: {rendered}"
        );
        assert!(
            rendered.contains("~50%"),
            "estimated percentage must be marked approximate: {rendered}"
        );
    }

    #[test]
    fn provider_reported_count_renders_without_an_approximation_marker() {
        let rendered = render(CtxBar::new(
            Some(100_000),
            Some("provider".to_string()),
            Some(180_000),
            Some(200_000),
        ));
        assert!(rendered.contains("100,000 / 200,000"));
        assert!(
            !rendered.contains('~'),
            "measured usage must not be marked approximate: {rendered}"
        );
        assert!(
            rendered.contains(" ctx:  100,000 / 200,000"),
            "measured form reserves the marker column so widths stay stable: {rendered}"
        );
    }

    #[test]
    fn calibrated_count_renders_an_approximation_marker() {
        let rendered = render(CtxBar::new(
            Some(90_000),
            Some("calibrated".to_string()),
            Some(128_000),
            Some(200_000),
        ));
        assert!(
            rendered.contains(" ctx: ~ 90,000 / 200,000"),
            "a calibrated post-trim count must be marked approximate: {rendered}"
        );
        assert!(
            rendered.contains("~45%"),
            "a calibrated percentage must be marked approximate: {rendered}"
        );
    }

    #[test]
    fn unknown_provenance_is_not_marked_approximate() {
        let rendered = render(CtxBar::new(
            Some(100_000),
            None,
            Some(180_000),
            Some(200_000),
        ));
        assert!(!rendered.contains('~'));
    }

    #[test]
    fn estimated_count_without_a_denominator_is_still_marked() {
        let rendered = render(CtxBar::new(
            Some(4_200),
            Some("estimate".to_string()),
            None,
            None,
        ));
        assert!(
            rendered.contains("~4,200 tokens"),
            "bare-count form must also mark estimates: {rendered}"
        );
    }
}

// ── InfoBar ─────────────────────────────────────────────────────────────────

use std::time::{Duration, Instant};

/// How long an info message stays on the bar before it auto-clears. Named so
/// the timeout is not a bare literal at the clear site.
pub const INFO_BAR_TTL: Duration = Duration::from_secs(10);

/// Severity of an info-bar message. Drives the colour; never matched on as a
/// string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoKind {
    /// Neutral operational note (e.g. "Fetching models for anthropic…").
    Info,
    /// A completed action worth confirming (e.g. "Model switched to …").
    Note,
    /// A failure the user should see (e.g. an RPC error).
    Error,
}

/// A single user-facing message shown on the info bar. Owned by the app layer
/// as `Option<InfoMessage>`; `None` means the bar is hidden. `set_at` drives the
/// [`INFO_BAR_TTL`] auto-clear in the app tick loop.
#[derive(Debug, Clone)]
pub struct InfoMessage {
    pub kind: InfoKind,
    pub text: String,
    pub set_at: Instant,
}

impl InfoMessage {
    pub fn new(kind: InfoKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            set_at: Instant::now(),
        }
    }

    pub fn info(text: impl Into<String>) -> Self {
        Self::new(InfoKind::Info, text)
    }

    pub fn note(text: impl Into<String>) -> Self {
        Self::new(InfoKind::Note, text)
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::new(InfoKind::Error, text)
    }

    /// `true` once the message has been visible for at least [`INFO_BAR_TTL`].
    pub fn is_expired(&self) -> bool {
        self.set_at.elapsed() >= INFO_BAR_TTL
    }
}

/// A one-row, single-line info bar. Renders the current message truncated to the
/// available width; stores the full text untruncated so a wider window shows
/// more without any state change.
pub struct InfoBar<'a> {
    message: Option<&'a InfoMessage>,
}

impl<'a> InfoBar<'a> {
    pub fn new(message: Option<&'a InfoMessage>) -> Self {
        Self { message }
    }

    #[cfg(test)]
    pub fn has_content(&self) -> bool {
        self.message.is_some()
    }

    /// Build the `Paragraph`, or `None` when there is no message. `width` is the
    /// available column count; the text is truncated (with an ellipsis) to fit.
    pub fn widget(&self, width: usize) -> Option<Paragraph<'static>> {
        let msg = self.message?;
        let palette = crate::theme::active();
        let color = match msg.kind {
            InfoKind::Info => palette.dim,
            InfoKind::Note => palette.accent,
            InfoKind::Error => palette.warn,
        };
        let text = truncate_to_width(&msg.text, width);
        Some(Paragraph::new(Line::from(Span::styled(
            text,
            Style::default().fg(color),
        ))))
    }
}

/// Truncate `s` to at most `width` display columns, appending an ellipsis when
/// it overflows. Grapheme boundaries and terminal display width stay aligned
/// with the renderer and hit geometry.
pub(crate) fn truncate_to_width(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if crate::display_width::display_width(s) <= width {
        return s.to_string();
    }
    if width == 1 {
        return "\u{2026}".to_string();
    }
    let keep = width - 1;
    let mut used = 0usize;
    let mut out = String::new();
    for (_, grapheme, grapheme_width) in crate::display_width::grapheme_widths(s) {
        if used + grapheme_width > keep {
            break;
        }
        out.push_str(grapheme);
        used += grapheme_width;
    }
    out.push('\u{2026}');
    out
}

// ── Panel lists and pickers ──────────────────────────────────────────────────

use ratatui::{
    Frame,
    layout::Rect,
    widgets::{Clear, List, ListItem, ListState, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use unicode_width::UnicodeWidthStr;

/// One visual language for the chat track and scrollable mode lists.
pub(crate) fn vertical_scrollbar() -> Scrollbar<'static> {
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("░"))
        .track_style(crate::theme::dim_style())
        .thumb_symbol("█")
        .thumb_style(crate::theme::body_style())
}

/// Single-line lists have a one-row heading and bottom inset. Use the offset
/// Ratatui actually settled on, not the selected index. No text column is lost.
pub(crate) fn render_panel_list(
    frame: &mut Frame,
    list: List<'_>,
    area: Rect,
    state: &mut ListState,
) {
    let count = list.len();
    frame.render_stateful_widget(list, area, state);
    let inner = area.inner(ratatui::layout::Margin::new(1, 1));
    render_scroll_track(frame, inner, count, state.offset());
}

/// Keep the scroll state in sync with the visible rows when the selected
/// detail changes or a terminal resize makes more content fit.
pub(crate) fn render_scrolled_lines(
    frame: &mut Frame,
    inner: Rect,
    lines: Vec<Line<'_>>,
    scroll: &mut u16,
) {
    let para = Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false });
    let count = para.line_count(inner.width.max(1));
    *scroll = usize::from(*scroll).min(count.saturating_sub(inner.height.into())) as u16;
    frame.render_widget(para.scroll((*scroll, 0)), inner);
    render_scroll_track(frame, inner, count, usize::from(*scroll));
}

/// Paint in the right inset, outside the text and its mouse targets.
pub(crate) fn render_scroll_track(frame: &mut Frame, inner: Rect, count: usize, offset: usize) {
    let height = usize::from(inner.height);
    if inner.is_empty() || count <= height || inner.right() >= frame.area().right() {
        return;
    }
    let track = Rect::new(inner.right(), inner.y, 1, inner.height);
    let mut scroll = ScrollbarState::new(count - height + 1)
        .viewport_content_length(height)
        .position(offset.min(count - height));
    frame.render_stateful_widget(vertical_scrollbar(), track, &mut scroll);
}

pub struct PickerModal<'a> {
    title: &'a str,
    items: &'a [String],
    cursor: usize,
}

impl<'a> PickerModal<'a> {
    pub fn new(title: &'a str, items: &'a [String], cursor: usize) -> Self {
        Self {
            title,
            items,
            cursor,
        }
    }

    pub fn area_for(title: &str, items: &[String], area: Rect) -> Option<Rect> {
        if items.is_empty() || area.width < 3 || area.height < 3 {
            return None;
        }

        // Keep this geometry in sync with `render` so mouse hit-testing lands
        // on the same rows the user sees.
        let longest = items
            .iter()
            .map(|s| UnicodeWidthStr::width(s.as_str()))
            .max()
            .unwrap_or(0)
            .max(UnicodeWidthStr::width(title));
        let inner_w = longest + 2; // 1 col padding each side
        let box_w = (inner_w + 2).max(12).min(area.width as usize) as u16;
        let box_h = (items.len() + 2).min(area.height as usize) as u16;

        let x = area.x + area.width.saturating_sub(box_w) / 2;
        let y = area.y + area.height.saturating_sub(box_h) / 2;
        Some(Rect::new(x, y, box_w, box_h))
    }

    /// Render the modal centered within `area`. No-op when there are no items.
    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let Some(modal_rect) = Self::area_for(self.title, self.items, area) else {
            return;
        };

        frame.render_widget(Clear, modal_rect);

        let block = crate::theme::outlined_popup_block(self.title);

        let items: Vec<ListItem> = self
            .items
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let style = if i == self.cursor {
                    crate::theme::selected_style()
                } else {
                    crate::theme::body_style()
                };
                ListItem::new(Span::styled(label.clone(), style))
            })
            .collect();

        let mut list_state = ListState::default();
        list_state.select(Some(self.cursor.min(self.items.len().saturating_sub(1))));

        let list = List::new(items)
            .block(block)
            .highlight_style(crate::theme::selected_style());

        frame.render_stateful_widget(list, modal_rect, &mut list_state);
    }
}

/// Owned state for a [`PickerModal`]: the items and the current cursor. Caller
/// holds this and drives it with the movement helpers; the widget borrows it for
/// rendering. Reusable by any surface that needs a string picker.
#[derive(Debug, Clone, Default)]
pub struct PickerState {
    pub items: Vec<String>,
    pub cursor: usize,
}

impl PickerState {
    /// Build a picker over `items`, pre-selecting `default` when present (else
    /// the first row).
    pub fn new(items: Vec<String>, default: Option<&str>) -> Self {
        let cursor = default
            .and_then(|d| items.iter().position(|i| i == d))
            .unwrap_or(0);
        Self { items, cursor }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn move_up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_down(&mut self) {
        if self.cursor + 1 < self.items.len() {
            self.cursor += 1;
        }
    }

    /// The currently highlighted value, if any.
    pub fn selected(&self) -> Option<&str> {
        self.items.get(self.cursor).map(String::as_str)
    }
}

#[cfg(test)]
mod info_bar_tests {
    use super::*;

    #[test]
    fn truncate_shorter_than_width_is_unchanged() {
        assert_eq!(truncate_to_width("model", 10), "model");
    }

    #[test]
    fn truncate_exact_width_is_unchanged() {
        assert_eq!(truncate_to_width("model", 5), "model");
    }

    #[test]
    fn truncate_overflow_appends_ellipsis() {
        assert_eq!(truncate_to_width("anthropic", 5), "anth\u{2026}");
    }

    #[test]
    fn truncate_zero_width_is_empty() {
        assert_eq!(truncate_to_width("anything", 0), "");
    }

    #[test]
    fn truncate_width_one_is_ellipsis() {
        assert_eq!(truncate_to_width("anything", 1), "\u{2026}");
    }

    #[test]
    fn truncate_respects_wide_grapheme_columns() {
        let truncated = truncate_to_width("agent界界", 7);
        assert_eq!(truncated, "agent\u{2026}");
        assert_eq!(crate::display_width::display_width(&truncated), 6);
    }

    #[test]
    fn fresh_message_is_not_expired() {
        let m = InfoMessage::info("hi");
        assert!(!m.is_expired());
    }

    #[test]
    fn ttl_aged_message_is_expired() {
        let mut m = InfoMessage::error("boom");
        m.set_at = Instant::now() - INFO_BAR_TTL - Duration::from_secs(1);
        assert!(m.is_expired());
    }

    #[test]
    fn no_message_renders_nothing() {
        let bar = InfoBar::new(None);
        assert!(!bar.has_content());
        assert!(bar.widget(80).is_none());
    }

    #[test]
    fn message_renders_widget() {
        let m = InfoMessage::note("switched");
        let bar = InfoBar::new(Some(&m));
        assert!(bar.has_content());
        assert!(bar.widget(80).is_some());
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;

    #[test]
    fn picker_survives_resize_below_its_preferred_width() {
        let items = vec!["local.test".to_string()];
        let small = Rect::new(2, 5, 8, 3);
        assert_eq!(PickerModal::area_for("Pick", &items, small), Some(small));
        assert!(PickerModal::area_for("Pick", &items, Rect::new(0, 0, 12, 2)).is_none());
    }

    #[test]
    fn area_for_uses_display_width_for_wide_items() {
        let items = vec!["界界界界界界".to_string()];

        let area = PickerModal::area_for("Pick", &items, Rect::new(0, 0, 80, 24)).unwrap();

        assert_eq!(area.width, 16);
    }

    #[test]
    fn area_for_uses_display_width_for_wide_title() {
        let items = vec!["one".to_string()];

        let area =
            PickerModal::area_for("界界界界界界界", &items, Rect::new(0, 0, 80, 24)).unwrap();

        assert_eq!(area.width, 18);
    }

    #[test]
    fn new_defaults_to_first_when_no_default() {
        let p = PickerState::new(vec!["a".into(), "b".into()], None);
        assert_eq!(p.cursor, 0);
        assert_eq!(p.selected(), Some("a"));
    }

    #[test]
    fn new_preselects_default_when_present() {
        let p = PickerState::new(vec!["a".into(), "b".into(), "c".into()], Some("b"));
        assert_eq!(p.cursor, 1);
        assert_eq!(p.selected(), Some("b"));
    }

    #[test]
    fn new_default_absent_falls_back_to_first() {
        let p = PickerState::new(vec!["a".into(), "b".into()], Some("zzz"));
        assert_eq!(p.cursor, 0);
    }

    #[test]
    fn movement_clamps_at_bounds() {
        let mut p = PickerState::new(vec!["a".into(), "b".into()], None);
        p.move_up(); // already at top
        assert_eq!(p.cursor, 0);
        p.move_down();
        assert_eq!(p.cursor, 1);
        p.move_down(); // already at bottom
        assert_eq!(p.cursor, 1);
    }

    #[test]
    fn empty_picker_has_no_selection() {
        let p = PickerState::default();
        assert!(p.is_empty());
        assert_eq!(p.selected(), None);
    }
}

//! Read-only TodoWrite tracker widget for the Code pane.
//!
//! Holds the last authoritative plan (whole-list replace) and owns the
//! show/hide state machine: auto-pop once on the first plan of a
//! session, after which the user's toggle is authoritative; a master
//! `enabled` flag hard-gates all rendering.
//!
//! The config-derived types this widget is built from
//! ([`TodoLocation`](crate::config::TodoLocation) and
//! [`TodoTrackerSettings`](crate::config::TodoTrackerSettings)) live in
//! [`crate::config`], the single owner of `zerocode-config.toml` parsing.

use crate::wire::{PlanEntry, PlanStatus};

// Re-export the config-owned runtime types so existing `crate::todo_tracker::*`
// call sites keep resolving after these moved to `crate::config` (their single
// owner). The widget below is built from them.
#[cfg(test)]
pub(crate) use crate::config::TodoLocation;
pub(crate) use crate::config::TodoTrackerSettings;

#[derive(Debug)]
pub(crate) struct TodoTracker {
    entries: Vec<PlanEntry>,
    visible: bool,
    has_ever_popped: bool,
    /// The resolved settings this tracker was built from. Retained so the
    /// active settings can be read back (e.g. as a fallback when a later
    /// config reload fails) without losing `enabled_at_start`.
    settings: TodoTrackerSettings,
}

impl TodoTracker {
    /// Construct from parsed `[todotracker]` settings.
    pub(crate) fn from_settings(settings: TodoTrackerSettings) -> Self {
        Self {
            entries: Vec::new(),
            visible: settings.enabled && settings.enabled_at_start,
            has_ever_popped: false,
            settings,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(location: TodoLocation, enabled: bool, enabled_at_start: bool) -> Self {
        Self::from_settings(TodoTrackerSettings {
            enabled,
            enabled_at_start,
            location,
            ..TodoTrackerSettings::default()
        })
    }

    /// The settings this tracker is currently running with.
    pub(crate) fn settings(&self) -> TodoTrackerSettings {
        self.settings
    }

    #[cfg(test)]
    pub(crate) fn location(&self) -> TodoLocation {
        self.settings.location
    }

    /// Side-panel target column width from config (left/right).
    #[cfg(test)]
    pub(crate) fn width(&self) -> u16 {
        self.settings.width
    }

    /// Bottom-strip max height from config.
    #[cfg(test)]
    pub(crate) fn max_height(&self) -> u16 {
        self.settings.max_height
    }

    /// Replace the plan wholesale. On the first non-empty plan of the
    /// session, auto-pop into view exactly once (unless master-disabled or the
    /// user already dismissed the tracker in this session).
    pub(crate) fn set_plan(&mut self, entries: Vec<PlanEntry>) {
        self.entries = entries;
        if self.settings.enabled && !self.has_ever_popped && !self.entries.is_empty() {
            self.visible = true;
            self.has_ever_popped = true;
        }
    }

    /// Rebuild the tracker for a newly-entered session from freshly resolved
    /// settings. The plan is per-session, so entries are dropped and the
    /// one-time auto-pop is re-armed; layout/visibility come from `settings`
    /// so a Config-pane edit takes effect on the next session transition
    /// (restart or switch), not only on a fresh session.
    pub(crate) fn reset_for_session(&mut self, settings: TodoTrackerSettings) {
        *self = Self::from_settings(settings);
    }

    /// User show/hide. Inert while master-disabled.
    pub(crate) fn toggle(&mut self) {
        if self.settings.enabled {
            self.visible = !self.visible;
        }
    }

    /// Explicitly hide the tracker while retaining the current plan.
    #[cfg(test)]
    pub(crate) fn hide(&mut self) {
        if self.settings.enabled {
            self.visible = false;
            self.has_ever_popped = true;
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.settings.enabled && self.visible
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> &[PlanEntry] {
        &self.entries
    }

    pub(crate) fn total(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn done(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.status == PlanStatus::Completed)
            .count()
    }

    /// Whether the tracker should be allocated layout space right now.
    /// Side panels always claim space when visible (placeholder when
    /// empty); the bottom strip claims space only when it has entries
    /// (terminal row height is precious).
    #[cfg(test)]
    pub(crate) fn wants_space(&self) -> bool {
        if !self.is_visible() {
            return false;
        }
        match self.settings.location {
            TodoLocation::Left | TodoLocation::Right => true,
            TodoLocation::Bottom => !self.entries.is_empty(),
        }
    }

    #[cfg(test)]
    pub(crate) fn render(
        &self,
        frame: &mut ratatui::Frame,
        area: ratatui::layout::Rect,
    ) -> Option<ratatui::layout::Rect> {
        self.render_with_close(frame, area, true)
    }

    pub(crate) fn render_docked(&self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        self.render_with_close(frame, area, false);
    }

    fn render_with_close(
        &self,
        frame: &mut ratatui::Frame,
        area: ratatui::layout::Rect,
        show_close: bool,
    ) -> Option<ratatui::layout::Rect> {
        use ratatui::style::{Modifier, Style};
        use ratatui::text::{Line, Span};
        use ratatui::widgets::Paragraph;

        use crate::theme;

        let total = self.total().to_string();
        let done = self.done().to_string();
        let title =
            crate::i18n::t_args("zc-todo-plan-title", &[("total", &total), ("done", &done)]);
        let close_rect = show_close.then(|| close_hit_rect(area)).flatten();
        let block = theme::drawer_block(&title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if let Some(rect) = close_rect {
            frame.render_widget(Paragraph::new(Span::styled("✕", theme::dim_style())), rect);
        }
        if self.entries.is_empty() {
            let placeholder = Paragraph::new(Span::styled(
                crate::i18n::t("zc-todo-plan-empty"),
                theme::dim_style(),
            ))
            .wrap(ratatui::widgets::Wrap { trim: true });
            frame.render_widget(placeholder, inner);
            return close_rect;
        }

        // Continuation rows start after the two-cell task marker.
        let text_width = inner.width.saturating_sub(2).max(1);
        let mut lines: Vec<Line> = Vec::with_capacity(self.entries.len());
        // The first rendered row of the in-progress task, so a long task that
        // wraps can be kept visible in the scroll window instead of being
        // pushed off it.
        let mut current_task_row: Option<usize> = None;
        for e in &self.entries {
            let (glyph, style, label): (&str, Style, &str) = match e.status {
                PlanStatus::Completed => (
                    "✔",
                    theme::dim_style().add_modifier(Modifier::DIM),
                    e.content.as_str(),
                ),
                PlanStatus::InProgress => (
                    "▶",
                    theme::accent_style(),
                    e.active_form.as_deref().unwrap_or(&e.content),
                ),
                PlanStatus::Pending => ("○", theme::body_style(), e.content.as_str()),
            };
            if e.status == PlanStatus::InProgress && current_task_row.is_none() {
                current_task_row = Some(lines.len());
            }
            let wrapped = crate::input_bar::wrap_visual_lines(label, text_width);
            for (line_index, visual) in wrapped.iter().enumerate() {
                let marker = if line_index == 0 {
                    format!("{glyph} ")
                } else {
                    "  ".to_string()
                };
                lines.push(Line::from(vec![
                    Span::styled(marker, style),
                    Span::styled(
                        label.get(visual.start..visual.end).unwrap_or_default(),
                        style,
                    ),
                ]));
            }
        }

        // Wrapping a single task can push later tasks outside the drawer. Keep
        // the current task visible by anchoring the scroll window on it.
        let scroll_offset =
            self.current_task_scroll_offset(current_task_row, lines.len(), inner.height);

        frame.render_widget(Paragraph::new(lines).scroll((scroll_offset, 0)), inner);
        close_rect
    }

    /// Scroll offset that keeps the in-progress task visible. Returns zero
    /// when nothing is in progress or everything fits, matching the unscrolled
    /// framing. `current_row` is the first rendered row of the in-progress
    /// task; `visible_rows` is the number of rows the drawer has.
    fn current_task_scroll_offset(
        &self,
        current_row: Option<usize>,
        total_lines: usize,
        visible_rows: u16,
    ) -> u16 {
        let visible_rows = usize::from(visible_rows);
        let Some(current_row) = current_row else {
            return 0;
        };
        if visible_rows == 0 || total_lines <= visible_rows {
            return 0;
        }
        let current_row = current_row.min(total_lines.saturating_sub(1));
        // Anchor the current row at the top of the window: the task (and its
        // wrapped continuation lines) sits at the start of what shows,
        // followed by the remaining pending tasks. Clamp to the end of the plan.
        current_row
            .min(total_lines.saturating_sub(visible_rows))
            .try_into()
            .unwrap_or(u16::MAX)
    }
}

fn close_hit_rect(area: ratatui::layout::Rect) -> Option<ratatui::layout::Rect> {
    (area.width >= 3 && area.height > 0)
        .then(|| ratatui::layout::Rect::new(area.x + area.width - 2, area.y, 1, 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{PlanEntry, PlanPriority, PlanStatus};

    /// Settings fixture mirroring the old `TodoTracker::new` shorthand.
    fn settings_for(
        location: TodoLocation,
        enabled: bool,
        enabled_at_start: bool,
    ) -> TodoTrackerSettings {
        TodoTrackerSettings {
            enabled,
            enabled_at_start,
            location,
            ..TodoTrackerSettings::default()
        }
    }

    fn entry(content: &str, status: PlanStatus) -> PlanEntry {
        PlanEntry {
            content: content.to_string(),
            status,
            priority: PlanPriority::Medium,
            active_form: None,
        }
    }

    #[test]
    fn settings_default_matches_schema_defaults() {
        let s = TodoTrackerSettings::default();
        assert!(s.enabled);
        assert!(!s.enabled_at_start);
        assert_eq!(s.location, TodoLocation::Right);
        assert_eq!(s.width, 32);
        assert_eq!(s.max_height, 5);
    }

    #[test]
    fn config_enabled_false_disables_tracker() {
        // `enabled = false` is the master gate: it must keep the running
        // tracker hidden even when a plan arrives.
        let s = TodoTrackerSettings {
            enabled: false,
            ..TodoTrackerSettings::default()
        };
        let mut t = TodoTracker::from_settings(s);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        assert!(
            !t.is_visible(),
            "enabled=false must keep the tracker hidden"
        );
        assert!(!t.wants_space());
    }

    #[test]
    fn config_enabled_at_start_shows_tracker_at_launch() {
        let s = TodoTrackerSettings {
            enabled: true,
            enabled_at_start: true,
            ..TodoTrackerSettings::default()
        };
        let t = TodoTracker::from_settings(s);
        assert!(
            t.is_visible(),
            "enabled_at_start=true must be visible at launch"
        );
    }

    #[test]
    fn config_width_and_max_height_flow_to_tracker() {
        let s = TodoTrackerSettings {
            width: 50,
            max_height: 9,
            ..TodoTrackerSettings::default()
        };
        let t = TodoTracker::from_settings(s);
        assert_eq!(t.width(), 50);
        assert_eq!(t.max_height(), 9);
    }

    #[test]
    fn disabled_never_visible_even_after_plan() {
        let mut t = TodoTracker::new(TodoLocation::Right, false, true);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        assert!(!t.is_visible());
        t.toggle();
        assert!(!t.is_visible(), "toggle is inert while master-disabled");
    }

    #[test]
    fn hidden_at_start_autopops_on_first_plan() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, false);
        assert!(!t.is_visible());
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        assert!(t.is_visible(), "first plan auto-pops");
    }

    #[test]
    fn autopop_is_one_time_toggle_authoritative_after() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, false);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        t.toggle();
        assert!(!t.is_visible());
        t.set_plan(vec![entry("B", PlanStatus::InProgress)]);
        assert!(!t.is_visible(), "toggle authoritative after first pop");
    }

    #[test]
    fn dismissal_before_first_plan_prevents_update_from_reopening() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.hide();
        assert!(!t.is_visible());

        t.set_plan(vec![entry("A", PlanStatus::InProgress)]);

        assert!(!t.is_visible(), "plan updates respect session dismissal");
        assert_eq!(t.entries()[0].content, "A");
    }

    #[test]
    fn keyboard_toggle_before_first_plan_preserves_existing_autopop() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.toggle();
        assert!(!t.is_visible());

        t.set_plan(vec![entry("A", PlanStatus::InProgress)]);

        assert!(
            t.is_visible(),
            "Ctrl+P hide does not consume first auto-pop"
        );
        assert_eq!(t.entries()[0].content, "A");
    }

    #[test]
    fn toggle_reopens_dismissed_plan_unchanged() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        t.hide();

        t.toggle();

        assert!(t.is_visible());
        assert_eq!(t.entries()[0].content, "A");
    }

    #[test]
    fn visible_at_start_when_enabled_at_start_true() {
        let t = TodoTracker::new(TodoLocation::Right, true, true);
        assert!(t.is_visible());
    }

    #[test]
    fn reset_for_session_clears_plan_and_visibility() {
        // A tracker that auto-popped for one session's plan must not carry
        // that plan (or its shown state) into the next session.
        let settings = settings_for(TodoLocation::Right, true, false);
        let mut t = TodoTracker::from_settings(settings);
        t.set_plan(vec![
            entry("A", PlanStatus::Pending),
            entry("B", PlanStatus::Completed),
        ]);
        assert!(t.is_visible(), "first plan auto-pops into view");
        assert_eq!(t.total(), 2);

        t.reset_for_session(settings);

        assert_eq!(t.total(), 0, "session switch clears the plan");
        assert_eq!(t.done(), 0);
        assert!(t.entries().is_empty());
        assert!(
            !t.is_visible(),
            "an auto-popped tracker hides again for the fresh session"
        );
    }

    #[test]
    fn reset_for_session_rearms_autopop() {
        // After a reset the one-time auto-pop must arm again so the next
        // session's first plan pops the tracker back into view.
        let settings = settings_for(TodoLocation::Right, true, false);
        let mut t = TodoTracker::from_settings(settings);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        t.reset_for_session(settings);
        assert!(!t.is_visible());
        t.set_plan(vec![entry("B", PlanStatus::InProgress)]);
        assert!(t.is_visible(), "post-reset first plan auto-pops again");
    }

    #[test]
    fn reset_for_session_restores_enabled_at_start_visibility() {
        // enabled_at_start=true means the tracker shows at each session's
        // launch, including after a switch.
        let settings = settings_for(TodoLocation::Right, true, true);
        let mut t = TodoTracker::from_settings(settings);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        t.toggle(); // hide it mid-session
        assert!(!t.is_visible());
        t.reset_for_session(settings);
        assert!(
            t.is_visible(),
            "enabled_at_start restores visibility on the new session"
        );
        assert_eq!(t.total(), 0);
    }

    #[test]
    fn reset_for_session_clears_dismissal_and_rearms_autopop() {
        let settings = settings_for(TodoLocation::Right, true, false);
        let mut t = TodoTracker::from_settings(settings);
        t.set_plan(vec![entry("old", PlanStatus::Pending)]);
        t.hide();

        t.reset_for_session(settings);
        t.set_plan(vec![entry("new", PlanStatus::Pending)]);

        assert!(
            t.is_visible(),
            "a reconstructed session auto-shows normally"
        );
        assert_eq!(t.entries()[0].content, "new");
    }

    #[test]
    fn reset_for_session_preserves_config() {
        // Layout/config knobs are per-install, not per-session — a reset
        // must keep location/width/max_height/enabled intact.
        let settings = TodoTrackerSettings {
            enabled: true,
            enabled_at_start: false,
            location: TodoLocation::Bottom,
            width: 42,
            max_height: 9,
        };
        let mut t = TodoTracker::from_settings(settings);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        t.reset_for_session(settings);
        assert_eq!(t.location(), TodoLocation::Bottom);
        assert_eq!(t.width(), 42);
        assert_eq!(t.max_height(), 9);
    }

    #[test]
    fn reset_for_session_master_disabled_stays_hidden() {
        let settings = settings_for(TodoLocation::Right, false, true);
        let mut t = TodoTracker::from_settings(settings);
        t.reset_for_session(settings);
        assert!(
            !t.is_visible(),
            "master-disabled tracker never shows, even after reset"
        );
    }

    #[test]
    fn set_plan_replaces_wholesale() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("A", PlanStatus::Pending),
            entry("B", PlanStatus::Pending),
        ]);
        t.set_plan(vec![entry("C", PlanStatus::Completed)]);
        assert_eq!(t.entries().len(), 1);
        assert_eq!(t.entries()[0].content, "C");
    }

    #[test]
    fn empty_plan_clears_entries_but_keeps_visibility() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        t.set_plan(vec![]);
        assert!(t.entries().is_empty());
        assert!(t.is_visible(), "clearing does not hide the panel");
    }

    #[test]
    fn done_count_and_total() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("A", PlanStatus::Completed),
            entry("B", PlanStatus::InProgress),
            entry("C", PlanStatus::Pending),
        ]);
        assert_eq!(t.total(), 3);
        assert_eq!(t.done(), 1);
    }

    // ── rendering tests ────────────────────────────────────────────────────

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    fn render_to_string(t: &TodoTracker, w: u16, h: u16) -> String {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            t.render(f, Rect::new(0, 0, w, h));
        })
        .unwrap();
        let buf = term.backend().buffer().clone();
        buf.content().iter().map(|c| c.symbol()).collect::<String>()
    }

    /// Render into a `TestBackend` and return the whole buffer so tests
    /// can inspect per-cell styling (foreground colours), not just text.
    fn render_to_buffer(t: &TodoTracker, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            t.render(f, Rect::new(0, 0, w, h));
        })
        .unwrap();
        term.backend().buffer().clone()
    }

    /// The foreground colour of the first cell whose symbol equals
    /// `needle` (a single grapheme — `TestBackend` stores one grapheme per
    /// cell). Used to prove entry spans carry themed colours.
    fn fg_of_symbol(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<ratatui::style::Color> {
        buf.content()
            .iter()
            .find(|c| c.symbol() == needle)
            .map(|c| c.fg)
    }

    #[test]
    fn renders_entries_with_status_glyphs() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("Alpha", PlanStatus::Completed),
            entry("Beta", PlanStatus::InProgress),
            entry("Gamma", PlanStatus::Pending),
        ]);
        let out = render_to_string(&t, 30, 8);
        assert!(out.contains("Alpha"));
        assert!(out.contains("Beta"));
        assert!(out.contains("Gamma"));
    }

    #[test]
    fn plan_items_wrap_on_word_boundaries_at_the_dock_width() {
        let task =
            "Review a long task across the narrow plan drawer and keep the final phrase visible";
        let mut tracker = TodoTracker::new(TodoLocation::Right, true, true);
        tracker.set_plan(vec![entry(task, PlanStatus::InProgress)]);
        let width = 18;
        let buffer = render_to_buffer(&tracker, width, 10);
        let rendered = buffer
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Review a long"), "{rendered}");
        assert!(rendered.contains("narrow"), "{rendered}");
        assert!(rendered.contains("plan drawer"), "{rendered}");
        assert!(rendered.contains("final phrase"), "{rendered}");
    }

    #[test]
    fn rendered_close_control_matches_hit_target() {
        let t = TodoTracker::new(TodoLocation::Right, true, true);
        let backend = TestBackend::new(24, 5);
        let mut term = Terminal::new(backend).unwrap();
        let mut rendered_close = None;

        term.draw(|f| {
            rendered_close = t.render(f, Rect::new(0, 0, 24, 5));
        })
        .unwrap();

        let close = rendered_close.expect("close target for visible panel");
        assert_eq!(close, Rect::new(22, 0, 1, 1));
        assert_eq!(term.backend().buffer()[(close.x, close.y)].symbol(), "✕");
    }

    #[test]
    fn render_obeys_active_theme() {
        // Regression guard: the tracker panel must paint from the active
        // ZeroCode theme, not ratatui defaults. Pin a known palette and
        // assert entry spans carry that theme's colours (routed through the
        // same colour-depth downgrade the renderer uses, so the assertion
        // is independent of the test terminal's detected depth).
        use ratatui::style::Color;

        let theme = crate::theme::theme_by_name("icy_blue").expect("icy_blue registered");
        let _guard = crate::theme::set_active_for_test(theme);

        let expect = |c: Color| crate::color_depth::downgrade(c);

        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("Alpha", PlanStatus::Completed),
            entry("Beta", PlanStatus::InProgress),
            entry("Gamma", PlanStatus::Pending),
        ]);
        let buf = render_to_buffer(&t, 30, 8);

        // Pending entry uses the theme body colour ("Gamma" → 'G').
        assert_eq!(
            fg_of_symbol(&buf, "G"),
            Some(expect(theme.body)),
            "pending entry must use theme body colour"
        );
        // In-progress uses the accent colour ("Beta" → 'B').
        assert_eq!(
            fg_of_symbol(&buf, "B"),
            Some(expect(theme.accent)),
            "in-progress entry must use theme accent colour"
        );
        // Completed uses the dim colour (unique '✔' glyph).
        assert_eq!(
            fg_of_symbol(&buf, "✔"),
            Some(expect(theme.dim)),
            "completed entry must use theme dim colour"
        );
        // No rendered cell should fall back to the terminal default fg:
        // every painted cell carries a themed colour.
        assert!(
            buf.content().iter().all(|c| c.fg != Color::Reset),
            "no cell should use the terminal default foreground"
        );
    }

    #[test]
    fn placeholder_obeys_active_theme() {
        // The empty-state placeholder must also honour the theme (dim
        // foreground), not the ratatui default.
        use ratatui::style::Color;

        let theme = crate::theme::theme_by_name("icy_blue").expect("icy_blue registered");
        let _guard = crate::theme::set_active_for_test(theme);

        let t = TodoTracker::new(TodoLocation::Right, true, true);
        let buf = render_to_buffer(&t, 24, 5);
        // "No active plan" → unique 'N' cell carries the placeholder style.
        assert_eq!(
            fg_of_symbol(&buf, "N"),
            Some(crate::color_depth::downgrade(theme.dim)),
            "empty placeholder must use theme dim colour"
        );
        assert!(
            buf.content().iter().all(|c| c.fg != Color::Reset),
            "no cell should use the terminal default foreground"
        );
    }

    #[test]
    fn terminal_theme_distinguishes_completed_from_pending() {
        use ratatui::style::{Color, Modifier};

        let theme = crate::theme::theme_by_name("terminal").expect("terminal registered");
        let _guard = crate::theme::set_active_for_test(theme);

        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("Completed", PlanStatus::Completed),
            entry("Pending", PlanStatus::Pending),
        ]);
        let buf = render_to_buffer(&t, 30, 7);
        let completed = buf
            .content()
            .iter()
            .find(|cell| cell.symbol() == "✔")
            .expect("completed row rendered");
        let pending = buf
            .content()
            .iter()
            .find(|cell| cell.symbol() == "○")
            .expect("pending row rendered");

        assert_eq!(completed.fg, Color::Reset);
        assert_eq!(pending.fg, Color::Reset);
        assert!(completed.modifier.contains(Modifier::DIM));
        assert!(!pending.modifier.contains(Modifier::DIM));
        assert_ne!(completed.modifier, pending.modifier);
    }

    #[test]
    fn in_progress_uses_active_form_when_present() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![PlanEntry {
            content: "Wire ACP".to_string(),
            status: PlanStatus::InProgress,
            priority: PlanPriority::Medium,
            active_form: Some("Wiring ACP".to_string()),
        }]);
        let out = render_to_string(&t, 30, 6);
        assert!(
            out.contains("Wiring ACP"),
            "active_form shown for in_progress"
        );
    }

    #[test]
    fn side_panel_shows_placeholder_when_empty() {
        let t = TodoTracker::new(TodoLocation::Right, true, true);
        assert!(t.wants_space());
        let out = render_to_string(&t, 24, 5);
        assert!(out.contains("No active plan"));
    }

    #[test]
    fn bottom_strip_wants_no_space_when_empty() {
        let t = TodoTracker::new(TodoLocation::Bottom, true, true);
        assert!(!t.wants_space(), "empty bottom strip claims zero rows");
    }

    #[test]
    fn bottom_strip_wants_space_with_entries() {
        let mut t = TodoTracker::new(TodoLocation::Bottom, true, true);
        t.set_plan(vec![entry("A", PlanStatus::Pending)]);
        assert!(t.wants_space());
    }

    /// Render into a `TestBackend` and return one string per row, so wrapped
    /// task lines are assertable row by row.
    fn rendered_rows(t: &TodoTracker, w: u16, h: u16) -> Vec<String> {
        let buf = render_to_buffer(t, w, h);
        buf.content()
            .chunks(w as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect()
    }

    #[test]
    fn wrapped_completed_tasks_do_not_hide_the_current_task() {
        // Long completed tasks wrap across the drawer; the InProgress row must
        // stay visible rather than be pushed past the bottom edge.
        let long_completed = || {
            entry(
                "long completed task that wraps across many rows because it is verbose and wordy",
                PlanStatus::Completed,
            )
        };
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            long_completed(),
            long_completed(),
            long_completed(),
            PlanEntry {
                content: "Current task".to_string(),
                status: PlanStatus::InProgress,
                priority: PlanPriority::Medium,
                active_form: None,
            },
        ]);
        let rows = rendered_rows(&t, 24, 8);
        let text = rows.join("\n");
        assert!(
            text.contains("Current task"),
            "current task must stay visible in the wrapped plan: {text}"
        );
    }

    #[test]
    fn wrapped_in_progress_task_renders_its_continuation_lines() {
        // The InProgress task is long enough to wrap; the wrapped continuation
        // lines must render inside the window, not only the first row.
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("completed task", PlanStatus::Completed),
            entry("a current task that wraps across several rows so the wrapped continuation must stay visible", PlanStatus::InProgress),
        ]);
        let rows = rendered_rows(&t, 18, 8);
        let text = rows.join("\n");
        assert!(
            text.contains("a current task"),
            "current task first line stays visible: {text}"
        );
        assert!(
            text.contains("continuation"),
            "the current task's wrapped continuation lines stay visible: {text}"
        );
    }

    #[test]
    fn short_plan_keeps_top_framing_with_no_scroll() {
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        t.set_plan(vec![
            entry("Alpha", PlanStatus::Completed),
            entry("Beta", PlanStatus::InProgress),
        ]);
        let rows = rendered_rows(&t, 30, 6);
        let text = rows.join("\n");
        assert!(text.contains("Alpha"), "first task visible: {text}");
        assert!(text.contains("Beta"), "second task visible: {text}");
    }

    #[test]
    fn long_plan_without_in_progress_keeps_top_framing() {
        // No task is in progress: show the beginning of the plan (the old
        // framing) rather than scrolling to a nonexistent current row.
        let mut t = TodoTracker::new(TodoLocation::Right, true, true);
        let mut entries = Vec::new();
        for i in 0..12 {
            entries.push(entry(&format!("pending task {i}"), PlanStatus::Pending));
        }
        t.set_plan(entries);
        let text = rendered_rows(&t, 24, 6).join("\n");
        assert!(
            text.contains("pending task 0"),
            "top of plan stays visible: {text}"
        );
    }
}

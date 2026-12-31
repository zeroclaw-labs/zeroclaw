//! ZeroClaw TUI colour palette and style helpers.
//! Shared between the onboarding UI (lib target) and the main chat TUI (binary
//! target). Not every helper is used by both targets.

use std::sync::{LazyLock, RwLock};

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Theme {
    pub title: Color,
    pub heading: Color,
    pub body: Color,
    pub dim: Color,
    pub accent: Color,
    pub warn: Color,
    pub selection_bg: Color,
    pub tool: Color,
    pub background: Color,
}

/// "Inherit shell" — uses the terminal's own default colours. Every
/// role is `Color::Reset`, and the app-level backdrop skips painting
/// when `background` is `Reset`, so a user's tuned terminal palette
/// shows through untouched.
const TERMINAL: Theme = Theme {
    title: Color::Reset,
    heading: Color::Reset,
    body: Color::Reset,
    dim: Color::Reset,
    accent: Color::Reset,
    warn: Color::Reset,
    selection_bg: Color::Reset,
    tool: Color::Reset,
    background: Color::Reset,
};

include!("generated_themes.rs");

pub(crate) const DEFAULT_THEME_NAME: &str = "icy_blue";

/// The authored inherit-shell sentinel. Real palettes come from
/// `GENERATED_THEMES`.
const AUTHORED_THEMES: &[(&str, Theme)] = &[("terminal", TERMINAL)];

/// Every named preset: the authored pair followed by the generated registry
/// themes. The single iteration point both lookup helpers walk.
fn all_themes() -> impl Iterator<Item = &'static (&'static str, Theme)> {
    AUTHORED_THEMES.iter().chain(GENERATED_THEMES.iter())
}

pub(crate) fn theme_by_name(name: &str) -> Option<Theme> {
    all_themes().find_map(|(n, t)| (*n == name).then_some(*t))
}

pub(crate) fn theme_names() -> impl Iterator<Item = &'static str> {
    all_themes().map(|(n, _)| *n)
}

static ACTIVE: LazyLock<RwLock<Theme>> = LazyLock::new(|| RwLock::new(default_theme()));

#[cfg(test)]
static ACTIVE_TEST_LOCK: LazyLock<std::sync::Mutex<()>> =
    LazyLock::new(|| std::sync::Mutex::new(()));

/// Per-agent theme overrides, keyed by agent alias. A process-global registry
/// mirroring `ACTIVE`: the Config pane writes here on assign/clear (live, no
/// restart), and the app loop reads it each frame to tint the Code/Chat pane
/// for the focused agent. Lazily created so the static stays const-initialised.
static AGENT_OVERRIDES: RwLock<Option<std::collections::HashMap<String, Theme>>> =
    RwLock::new(None);

/// Replace the whole agent-override registry (loaded once at startup).
pub(crate) fn set_agent_overrides(map: std::collections::HashMap<String, Theme>) {
    if let Ok(mut guard) = AGENT_OVERRIDES.write() {
        *guard = Some(map);
    }
}

/// Insert or replace one agent's override (live assign from the Config pane).
pub(crate) fn set_agent_override(alias: &str, theme: Theme) {
    if let Ok(mut guard) = AGENT_OVERRIDES.write() {
        guard
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(alias.to_string(), theme);
    }
}

/// Remove one agent's override (live clear from the Config pane).
pub(crate) fn clear_agent_override(alias: &str) {
    if let Ok(mut guard) = AGENT_OVERRIDES.write()
        && let Some(map) = guard.as_mut()
    {
        map.remove(alias);
    }
}

/// The override palette for `alias`, if any. Read each frame by the app loop.
pub(crate) fn agent_override(alias: &str) -> Option<Theme> {
    AGENT_OVERRIDES
        .read()
        .ok()
        .and_then(|g| g.as_ref().and_then(|m| m.get(alias).copied()))
}

pub(crate) fn set_active(theme: Theme) {
    if let Ok(mut guard) = ACTIVE.write() {
        *guard = theme;
    }
}

pub(crate) fn active() -> Theme {
    let raw = active_raw();
    Theme {
        title: crate::color_depth::downgrade(raw.title),
        heading: crate::color_depth::downgrade(raw.heading),
        body: crate::color_depth::downgrade(raw.body),
        dim: crate::color_depth::downgrade(raw.dim),
        accent: crate::color_depth::downgrade(raw.accent),
        warn: crate::color_depth::downgrade(raw.warn),
        selection_bg: crate::color_depth::downgrade(raw.selection_bg),
        tool: crate::color_depth::downgrade(raw.tool),
        background: crate::color_depth::downgrade(raw.background),
    }
}

/// The stored palette without colour-depth downgrade. Used to snapshot and
/// restore the base theme around a per-frame override swap: `set_active` stores
/// raw RGB, so save/restore must round-trip the raw value, not the downgraded
/// one `active()` returns.
pub(crate) fn active_raw() -> Theme {
    ACTIVE
        .read()
        .map(|g| *g)
        .unwrap_or_else(|_| default_theme())
}

#[cfg(test)]
pub(crate) struct ActiveThemeTestGuard {
    previous: Theme,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for ActiveThemeTestGuard {
    fn drop(&mut self) {
        set_active(self.previous);
    }
}

#[cfg(test)]
pub(crate) fn set_active_for_test(theme: Theme) -> ActiveThemeTestGuard {
    let lock = ACTIVE_TEST_LOCK
        .lock()
        .expect("active theme test lock poisoned");
    let previous = active_raw();
    set_active(theme);
    ActiveThemeTestGuard {
        previous,
        _lock: lock,
    }
}

pub(crate) fn default_theme() -> Theme {
    theme_by_name(DEFAULT_THEME_NAME).expect("default theme must be present in theme registry")
}

/// The graceful-fallback palette for an unknown theme name: the inherit-shell
/// `terminal` theme. Always present in the registry, so resolution never fails
/// just because a config names a theme this build doesn't have.
pub(crate) fn fallback_theme() -> Theme {
    TERMINAL
}

pub(crate) fn fg_primary() -> Color {
    active().body
}

pub(crate) fn selection_bg() -> Color {
    active().selection_bg
}

/// The active theme's canvas colour. `Color::Reset` means "inherit the
/// terminal" — the app-level backdrop skips painting in that case.
#[cfg(test)]
pub(crate) fn background() -> Color {
    active().background
}

/// Full-screen backdrop style painting the theme background. Returns
/// `None` when the theme inherits the terminal (`background == Reset`),
/// so the caller can skip the backdrop entirely.
pub(crate) fn backdrop_style() -> Option<Style> {
    let fill = fill_style();
    fill.bg.map(|_| fill)
}

pub(crate) fn title_style() -> Style {
    Style::default()
        .fg(active().title)
        .add_modifier(Modifier::BOLD)
}

pub(crate) fn heading_style() -> Style {
    Style::default()
        .fg(active().heading)
        .add_modifier(Modifier::BOLD)
}

pub(crate) fn body_style() -> Style {
    Style::default().fg(active().body)
}

pub(crate) fn dim_style() -> Style {
    Style::default().fg(active().dim)
}

pub(crate) fn accent_style() -> Style {
    Style::default()
        .fg(active().accent)
        .add_modifier(Modifier::BOLD)
}

pub(crate) fn warn_style() -> Style {
    Style::default().fg(active().warn)
}

/// Positive / "free" / savings emphasis. No palette role maps cleanly to
/// "good", so this uses a stable green that reads as $0 / free work across
/// themes (matching the CLI's green-for-free convention).
pub(crate) fn success_style() -> Style {
    Style::default().fg(Color::Green)
}

// Agent-session status dots (sidebar). Like `success_style`, these use ANSI
// base colors rather than palette roles so the traffic-light semantics stay
// stable across themes and inherit the user's terminal palette.

/// Session is idle and ready for input.
pub(crate) fn status_ready_style() -> Style {
    Style::default().fg(Color::Green)
}

/// Session has a turn in flight.
pub(crate) fn status_running_style() -> Style {
    Style::default().fg(Color::Blue)
}

/// Session is blocked on a human (approval or elicitation).
pub(crate) fn status_attention_style() -> Style {
    Style::default().fg(Color::Yellow)
}

/// Session hit an error (failed turn or lost session).
pub(crate) fn status_error_style() -> Style {
    Style::default().fg(Color::Red)
}

pub(crate) fn selected_style() -> Style {
    let t = active();
    Style::default()
        .fg(t.title)
        .bg(t.selection_bg)
        .add_modifier(Modifier::BOLD)
}

/// Selection highlight without a foreground override: only the selection
/// background and bold. Use where row spans carry their own meaningful colours
/// (e.g. the theme list's palette swatches) that a full `selected_style` would
/// otherwise patch away.
pub(crate) fn selected_bg_style() -> Style {
    Style::default()
        .bg(active().selection_bg)
        .add_modifier(Modifier::BOLD)
}

/// Retained ("you are here") selection for a pane that does NOT currently hold
/// the cursor. Distinct from `selected_style` (the active cursor): no bold and a
/// dim foreground so the row reads as a remembered position, not the live focus.
pub(crate) fn selected_inactive_style() -> Style {
    let t = active();
    Style::default().fg(t.dim).bg(t.selection_bg)
}

/// Inactive ("you are here") selection without a foreground override: the
/// selection background only, for rows whose spans carry their own meaningful
/// colours (theme swatches) that a dim fg would flatten.
pub(crate) fn selected_inactive_bg_style() -> Style {
    Style::default().bg(active().selection_bg)
}

pub(crate) fn selection_highlight(focused: bool, preserve_fg: bool) -> Style {
    match (focused, preserve_fg) {
        (true, false) => selected_style(),
        (true, true) => selected_bg_style(),
        (false, false) => selected_inactive_style(),
        (false, true) => selected_inactive_bg_style(),
    }
}

/// Border of the composer while it owns the keyboard. When the theme does
/// not define a palette, the foreground already tracks the terminal default,
/// so bold is enough to show focus.
pub(crate) fn input_border_style() -> Style {
    let t = active_raw();
    if t.background == Color::Reset {
        title_style().add_modifier(Modifier::BOLD)
    } else {
        title_style()
    }
}

pub(crate) fn input_style() -> Style {
    Style::default().fg(active().body)
}

/// "You:" label in the chat conversation.
pub(crate) fn user_label_style() -> Style {
    Style::default()
        .fg(active().heading)
        .add_modifier(Modifier::BOLD)
}

/// "Agent:" label in the chat conversation.
pub(crate) fn agent_label_style() -> Style {
    Style::default()
        .fg(active().title)
        .add_modifier(Modifier::BOLD)
}

/// Error messages (error phase, etc.).
pub(crate) fn error_style() -> Style {
    Style::default().fg(active().accent)
}

/// Tool call label `[tool: name]`.
pub(crate) fn tool_label_style() -> Style {
    Style::default()
        .fg(active().tool)
        .add_modifier(Modifier::BOLD)
}

/// Inline code spans in markdown.
pub(crate) fn code_inline_style() -> Style {
    Style::default().fg(active().warn)
}

/// Code block body lines.
pub(crate) fn code_block_style() -> Style {
    Style::default().fg(active().body)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyntaxScope {
    Keyword,
    StorageType,
    StringLit,
    Constant,
    Type,
    Function,
    Variable,
    Comment,
    Operator,
    Punctuation,
    Attribute,
    DiffPlus,
    DiffMinus,
    Plain,
}

impl SyntaxScope {
    /// Fold a tree-sitter highlight name into a [`SyntaxScope`]. This is the
    /// single place inkjet's string scopes cross into the typed world; every
    /// downstream colour choice matches on the enum, never the raw string.
    pub(crate) fn classify(name: &str) -> Self {
        let head = name.split('.').next().unwrap_or(name);
        let storage = name.starts_with("keyword.storage");
        match head {
            "keyword" if storage => Self::StorageType,
            "keyword" => Self::Keyword,
            "string" | "escape" => Self::StringLit,
            "constant" => Self::Constant,
            "type" | "constructor" => Self::Type,
            "function" => Self::Function,
            "variable" => Self::Variable,
            "comment" => Self::Comment,
            "operator" => Self::Operator,
            "punctuation" => Self::Punctuation,
            "attribute" | "tag" | "label" | "namespace" | "special" | "markup" => Self::Attribute,
            "diff" if name.starts_with("diff.plus") => Self::DiffPlus,
            "diff" if name.starts_with("diff.minus") => Self::DiffMinus,
            _ => Self::Plain,
        }
    }

    /// The active-theme foreground colour for this scope. Maps each token
    /// category onto one of the nine theme roles so the palette follows the
    /// theme registry instead of a second hardcoded colour set.
    pub(crate) fn color(self) -> Color {
        let t = active();
        match self {
            Self::Keyword => t.tool,
            Self::StorageType => t.warn,
            Self::StringLit => t.heading,
            Self::Constant => t.accent,
            Self::Type => t.title,
            Self::Function => t.title,
            Self::Variable => t.body,
            Self::Comment => t.dim,
            Self::Operator => t.body,
            Self::Punctuation => t.dim,
            Self::Attribute => t.warn,
            Self::DiffPlus => t.heading,
            Self::DiffMinus => t.accent,
            Self::Plain => t.body,
        }
    }
}

/// Build the highlight-colour table indexed by inkjet's `Highlight.0`, mapping
/// each `HIGHLIGHT_NAMES` scope through [`SyntaxScope`] onto a themed colour.
/// Rebuilt per call so a live theme swap is reflected on the next render.
pub(crate) fn syntax_colors(names: &[&str]) -> Vec<Color> {
    names
        .iter()
        .map(|n| SyntaxScope::classify(n).color())
        .collect()
}

/// Thought / thinking output.
pub(crate) fn thought_style() -> Style {
    Style::default()
        .fg(active().dim)
        .add_modifier(Modifier::ITALIC)
}

/// Approval overlay border (warning tone).
pub(crate) fn approval_border_style() -> Style {
    Style::default().fg(active().warn)
}

/// Highlight style for list items (agent picker, session list).
pub(crate) fn list_highlight_style() -> Style {
    Style::default()
        .fg(active().heading)
        .add_modifier(Modifier::BOLD)
}

/// Theme-tinted background for navigation, lists and secondary surfaces.
pub(crate) fn panel_surface_style() -> Style {
    let t = active();
    if t.background == Color::Reset {
        return body_style();
    }
    let raw = active_raw();
    let (Color::Rgb(r, g, b), Color::Rgb(sr, sg, sb)) = (raw.background, raw.selection_bg) else {
        return fill_style();
    };
    let mix = |base: u8, accent: u8| ((u16::from(base) * 3 + u16::from(accent)) / 4) as u8;
    Style::default()
        .fg(t.body)
        .bg(crate::color_depth::downgrade(Color::Rgb(
            mix(r, sr),
            mix(g, sg),
            mix(b, sb),
        )))
}

/// A title occupies the first row. Padding keeps the same inset as the prompt
/// and leaves the last column free for scrolling or resizing, without a frame.
pub(crate) fn workspace_block(
    title: impl Into<ratatui::text::Line<'static>>,
) -> ratatui::widgets::Block<'static> {
    use ratatui::widgets::{Block, Padding};
    Block::default()
        .title(title)
        .padding(Padding::new(1, 1, 0, 1))
        .style(fill_style())
}

/// Keep one cell of space on every side, including on untitled lists. Mouse
/// and scroll handlers use the same inner rectangle as the old framed panels.
pub(crate) fn panel_block(title: &str) -> ratatui::widgets::Block<'static> {
    let title = title.trim();
    if title.is_empty() {
        return ratatui::widgets::Block::default()
            .padding(ratatui::widgets::Padding::uniform(1))
            .style(fill_style());
    }
    workspace_block(ratatui::text::Span::styled(
        format!(" {title}"),
        title_style(),
    ))
}

pub(crate) fn drawer_block(title: &str) -> ratatui::widgets::Block<'static> {
    panel_block(title).style(panel_surface_style())
}

/// Sub-tabs have fixed gaps: mouse routing uses their display width too.
pub(crate) const TAB_GAP: &str = "   ";

pub(crate) fn subtab_style(selected: bool) -> Style {
    if !selected {
        return dim_style();
    }
    let palette = active();
    if palette.selection_bg == palette.background {
        title_style().add_modifier(Modifier::REVERSED)
    } else {
        selected_style()
    }
}

/// A framed popup sharing the composer's active outline (`input_border_style`)
/// and solid theme canvas fill so interactive pickers (session, directory, file
/// attachment) separate cleanly from the conversation behind them.
pub(crate) fn outlined_popup_block(title: &str) -> ratatui::widgets::Block<'static> {
    let mut block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_style(input_border_style())
        .style(fill_style());
    let title = title.trim();
    if !title.is_empty() {
        block = block.title(ratatui::text::Span::styled(
            format!(" {title} "),
            title_style(),
        ));
    }
    block
}

/// A modal/overlay panel: themed accent border, bold accent title, and a
/// solid theme-background fill so the modal interior never shows through
/// to the terminal default after a `Clear`.
pub(crate) fn modal_block(title: &str) -> ratatui::widgets::Block<'static> {
    let mut block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_style(accent_style())
        .style(fill_style());
    if !title.is_empty() {
        block = block.title(ratatui::text::Span::styled(
            title.to_string(),
            accent_style(),
        ));
    }
    block
}

/// Solid panel fill: theme body foreground on the theme background. Used
/// to back modals so their interior matches the active palette instead of
/// the terminal default. Falls back to body-only when the theme inherits
/// the terminal (`background == Reset`).
pub(crate) fn fill_style() -> Style {
    let t = active();
    let s = Style::default().fg(t.body);
    if t.background == Color::Reset {
        s
    } else {
        s.bg(t.background)
    }
}

/// A quieter version of the selection surface for persistent chrome. Mix
/// before quantizing so the same palette works on light and low-color terminals.
pub(crate) fn surface_style() -> Style {
    let t = active_raw();
    let (Color::Rgb(r, g, b), Color::Rgb(sr, sg, sb)) = (t.background, t.selection_bg) else {
        return body_style();
    };
    let mix = |a: u8, b: u8| ((u16::from(a) * 2 + u16::from(b)) / 3) as u8;
    let surface = Color::Rgb(mix(r, sr), mix(g, sg), mix(b, sb));
    body_style().bg(crate::color_depth::downgrade(surface))
}

/// Keep the active mode distinct even when the terminal supplies both colors.
pub(crate) fn active_tab_style() -> Style {
    let t = active();
    if t.title == t.background {
        return title_style().add_modifier(Modifier::REVERSED);
    }
    Style::default()
        .fg(t.background)
        .bg(t.title)
        .add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icy_blue_rgb_unchanged() {
        let t = theme_by_name("icy_blue").expect("icy_blue registered");
        assert_eq!(t.title, Color::Rgb(100, 200, 255));
        assert_eq!(t.heading, Color::Rgb(140, 230, 255));
        assert_eq!(t.body, Color::Rgb(220, 240, 255));
        assert_eq!(t.dim, Color::Rgb(80, 130, 170));
        assert_eq!(t.accent, Color::Rgb(255, 100, 80));
        assert_eq!(t.warn, Color::Rgb(255, 220, 80));
        assert_eq!(t.selection_bg, Color::Rgb(30, 60, 100));
        assert_eq!(t.tool, Color::Rgb(180, 140, 255));
    }

    #[test]
    fn surface_style_stays_legible_without_a_background() {
        // The inherited terminal theme has no canvas to blend with; the chrome
        // must not invent one.
        let _guard = set_active_for_test(fallback_theme());
        let style = surface_style();
        assert_eq!(style.fg, Some(active().body));
        assert_eq!(style.bg, None);
    }

    #[test]
    fn active_tab_style_keeps_the_glyph_distinct_in_terminal_theme() {
        // With every role reset, an inverted pill keeps the active mode
        // visible without borrowing a color the theme does not define.
        let _guard = set_active_for_test(fallback_theme());
        assert!(active_tab_style().add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn panel_surfaces_are_quiet_and_use_theme_safe_backgrounds() {
        let _guard = set_active_for_test(theme_by_name("icy_blue").expect("icy_blue registered"));
        let area = ratatui::layout::Rect::new(4, 2, 24, 12);
        for palette in [
            default_theme(),
            theme_by_name("operator_light").unwrap(),
            fallback_theme(),
        ] {
            set_active(palette);
            let block = drawer_block("Agents");
            let inner = ratatui::layout::Rect::new(5, 3, 22, 10);
            assert_eq!(block.inner(area), inner);
            assert_eq!(panel_block("").inner(area), inner);
            assert_eq!(panel_block("Title").inner(area), inner);
            let surface = panel_surface_style();
            assert_eq!(surface.fg, Some(active().body));
            assert_eq!(surface.bg.is_none(), palette.background == Color::Reset);
        }
    }

    #[test]
    fn unknown_theme_is_none() {
        assert!(theme_by_name("no-such-theme").is_none());
    }

    #[test]
    fn default_is_registered() {
        assert!(theme_by_name(DEFAULT_THEME_NAME).is_some());
    }

    #[test]
    fn set_active_swaps_palette() {
        // `active()` routes through the colour-depth downgrade; assert on the
        // stored palette via the registry lookup so the test is independent of
        // the terminal depth detected in the test environment.
        let _theme_guard = set_active_for_test(theme_by_name("nord_dark").unwrap());
        assert_eq!(active_raw().title, Color::Rgb(136, 192, 208));
        set_active(theme_by_name("icy_blue").unwrap());
        assert_eq!(active_raw().title, Color::Rgb(100, 200, 255));
    }

    #[test]
    fn registry_themes_are_present() {
        // Parity guard: the generated table mirrors the dashboard registry.
        // A representative spread of registry ids must resolve, proving the
        // build-time generation ran and the kebab→snake mapping applied.
        for name in [
            "default_dark",
            "default_light",
            "dracula",
            "nord_dark",
            "rose_pine_moon",
            "everforest_dark",
            "material_light",
            "hacker_green",
            "oxocarbon",
        ] {
            assert!(
                theme_by_name(name).is_some(),
                "registry theme '{name}' missing"
            );
        }
    }

    #[test]
    fn theme_names_are_snake_case() {
        let ok = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                && !s.starts_with('_')
                && !s.ends_with('_')
        };
        for name in theme_names() {
            assert!(ok(name), "theme name '{name}' is not snake_case");
        }
        assert!(ok(DEFAULT_THEME_NAME), "default theme name not snake_case");
    }

    #[test]
    fn default_theme_is_icy_blue() {
        assert_eq!(DEFAULT_THEME_NAME, "icy_blue");
        assert_eq!(
            default_theme(),
            theme_by_name(DEFAULT_THEME_NAME).expect("default registered")
        );
    }
}

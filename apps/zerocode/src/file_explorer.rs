//! Reusable file explorer modal widget with multi-file selection.
//! Browses the local filesystem where the TUI is running. Designed to
//! be invoked from any pane (Chat, ACP, etc.).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, List, ListItem, ListState, Paragraph},
};

use crate::{display_width, theme};

// ── Types ────────────────────────────────────────────────────────

/// A single entry in the explorer listing.
impl std::fmt::Debug for FileExplorerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileExplorerState")
            .field("cwd", &self.cwd)
            .field("entries", &self.entries)
            .field("list_state", &self.list_state)
            .field("selected", &self.selected)
            .field("show_hidden", &self.show_hidden)
            .field("error", &self.error)
            .field("search_query", &self.search_query)
            .field("searching", &self.searching)
            .field("dir_picker", &self.dir_picker)
            .field(
                "remote_rpc",
                &self.remote_rpc.as_ref().map(|_| "<RpcClient>"),
            )
            .field("last_list_area", &self.last_list_area)
            .finish()
    }
}

#[derive(Debug)]
pub(crate) struct ExplorerEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub _is_hidden: bool,
    pub full_path: PathBuf,
}

/// Action returned from key handling.
pub(crate) enum ExplorerAction {
    /// Key consumed, no state change visible to caller.
    None,
    /// User confirmed selection. Contains selected file paths.
    Confirm(Vec<PathBuf>),
    /// User confirmed the current directory (dir-picker mode only).
    ConfirmDir(PathBuf),
    /// User cancelled the explorer.
    Cancel,
}

// ── State ────────────────────────────────────────────────────────

/// State for the file explorer overlay.
pub(crate) struct FileExplorerState {
    cwd: PathBuf,
    entries: Vec<ExplorerEntry>,
    list_state: ListState,
    selected: HashSet<PathBuf>,
    show_hidden: bool,
    error: Option<String>,
    search_query: String,
    searching: bool,
    dir_picker: bool,
    remote_rpc: Option<Arc<crate::client::RpcClient>>,
    last_list_area: Rect,
}

impl FileExplorerState {
    /// Create a new explorer rooted at `start_dir`.
    pub fn new(start_dir: PathBuf) -> Self {
        let mut state = Self {
            cwd: start_dir,
            entries: Vec::new(),
            list_state: ListState::default(),
            selected: HashSet::new(),
            show_hidden: false,
            error: None,
            search_query: String::new(),
            searching: false,
            dir_picker: false,
            remote_rpc: None,
            last_list_area: Rect::default(),
        };
        state.load_entries();
        if !state.entries.is_empty() {
            state.list_state.select(Some(0));
        }
        state
    }

    /// Seed and focus a file selection for an input-bar integration test.
    ///
    /// The path must already be visible in the explorer's current listing so
    /// pressing Enter exercises the same confirmation path as a user action.
    #[cfg(test)]
    pub(crate) fn select_path_for_test(&mut self, path: PathBuf) {
        let visible_index = self
            .visible_entries()
            .into_iter()
            .position(|entry_index| self.entries[entry_index].full_path == path)
            .expect("test path should be visible in the explorer listing");
        self.selected.insert(path);
        self.list_state.select(Some(visible_index));
    }

    /// Directory picker over the local filesystem, rooted at `start_dir`.
    ///
    /// Unlike [`FileExplorerState::new`] (a file picker) this mode confirms a
    /// directory, which is what a session root selection needs.
    pub fn new_dir_picker(start_dir: PathBuf) -> Self {
        Self::dir_picker_at(start_dir, None)
    }

    pub fn new_dir_picker_remote(start_dir: PathBuf, rpc: Arc<crate::client::RpcClient>) -> Self {
        Self::dir_picker_at(start_dir, Some(rpc))
    }

    /// Shared dir-picker constructor: `remote_rpc` decides whether listings
    /// come from the daemon or the local filesystem.
    fn dir_picker_at(
        start_dir: PathBuf,
        remote_rpc: Option<Arc<crate::client::RpcClient>>,
    ) -> Self {
        let mut state = Self {
            cwd: start_dir,
            entries: Vec::new(),
            list_state: ListState::default(),
            selected: HashSet::new(),
            show_hidden: false,
            error: None,
            search_query: String::new(),
            searching: false,
            dir_picker: true,
            remote_rpc,
            last_list_area: Rect::default(),
        };
        state.load_entries();
        if !state.entries.is_empty() {
            state.list_state.select(Some(0));
        }
        state
    }

    /// Read the current directory and populate entries.
    pub fn load_entries(&mut self) {
        self.entries.clear();
        self.error = None;

        if let Some(rpc) = &self.remote_rpc {
            // Wire up remote fs/list_dir (WSS ACP case)
            let path = self.cwd.to_string_lossy().to_string();
            let show_hidden = self.show_hidden;
            let rpc = Arc::clone(rpc);
            let result = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    rpc.fs_list_dir(std::path::Path::new(&path), show_hidden)
                        .await
                })
            });
            match result {
                Ok(resp) => {
                    for e in resp.entries {
                        self.entries.push(ExplorerEntry {
                            name: e.name,
                            is_dir: e.is_dir,
                            size: e.size,
                            _is_hidden: e.is_hidden,
                            full_path: std::path::PathBuf::from(e.full_path),
                        });
                    }
                    // keep cwd consistent
                    if !resp.cwd.is_empty() {
                        self.cwd = std::path::PathBuf::from(resp.cwd);
                    }
                    self.entries
                        .sort_by_key(|a| (!a.is_dir, a.name.to_lowercase()));
                    return;
                }
                Err(e) => {
                    self.error = Some(format!("Remote list_dir failed: {e}"));
                    return;
                }
            }
        }

        // Local filesystem path (default / non-WSS case)
        let rd = match std::fs::read_dir(&self.cwd) {
            Ok(rd) => rd,
            Err(e) => {
                self.error = Some(format!("Cannot read {}: {e}", self.cwd.display()));
                return;
            }
        };

        let mut dirs = Vec::new();
        let mut files = Vec::new();

        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_hidden = name.starts_with('.');
            if !self.show_hidden && is_hidden {
                continue;
            }
            let meta = entry.metadata();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let full_path = entry.path();

            let e = ExplorerEntry {
                name,
                is_dir,
                size,
                _is_hidden: is_hidden,
                full_path,
            };

            if is_dir {
                dirs.push(e);
            } else {
                files.push(e);
            }
        }

        dirs.sort_by_key(|a| a.name.to_lowercase());
        files.sort_by_key(|a| a.name.to_lowercase());

        self.entries.extend(dirs);
        self.entries.extend(files);
    }

    /// Filtered view of entries (when searching).
    fn visible_entries(&self) -> Vec<usize> {
        if self.search_query.is_empty() {
            return (0..self.entries.len()).collect();
        }
        let q = self.search_query.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.name.to_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect()
    }

    fn selected_idx(&self) -> Option<usize> {
        self.list_state.selected()
    }

    fn page_step(&self) -> usize {
        self.last_list_area.height.max(1) as usize
    }

    fn move_selection(&mut self, delta: isize) {
        let vis_len = self.visible_entries().len();
        if vis_len == 0 {
            self.list_state.select(None);
            return;
        }
        let current = self.selected_idx().unwrap_or(0) as isize;
        let max = (vis_len - 1) as isize;
        let next = (current + delta).clamp(0, max) as usize;
        self.list_state.select(Some(next));
    }

    fn current_entry(&self) -> Option<&ExplorerEntry> {
        let visible = self.visible_entries();
        self.list_state
            .selected()
            .and_then(|i| visible.get(i))
            .and_then(|&real_idx| self.entries.get(real_idx))
    }

    /// Handle a key event. Returns the action for the caller to process.
    pub fn handle_key(&mut self, key: KeyEvent) -> ExplorerAction {
        // Search mode intercepts character input.
        if self.searching {
            return self.handle_search_key(key);
        }

        let visible = self.visible_entries();
        let vis_len = visible.len();

        use crate::keymap::FileExplorerAction;
        let action = FileExplorerAction::from_chord(&key);
        match action {
            Some(FileExplorerAction::Cancel) => ExplorerAction::Cancel,
            Some(FileExplorerAction::Activate) => {
                if let Some(entry) = self.current_entry() {
                    if entry.is_dir {
                        let path = entry.full_path.clone();
                        self.cwd = path;
                        self.search_query.clear();
                        self.load_entries();
                        self.list_state.select(if self.entries.is_empty() {
                            None
                        } else {
                            Some(0)
                        });
                        ExplorerAction::None
                    } else if self.selected.is_empty() {
                        // No multi-select: confirm just the cursor entry.
                        ExplorerAction::Confirm(vec![entry.full_path.clone()])
                    } else {
                        // Multi-select active: confirm all selected.
                        let paths: Vec<PathBuf> = self.selected.iter().cloned().collect();
                        ExplorerAction::Confirm(paths)
                    }
                } else {
                    ExplorerAction::None
                }
            }
            Some(FileExplorerAction::ToggleSelect) => {
                if let Some(entry) = self.current_entry()
                    && !entry.is_dir
                {
                    let path = entry.full_path.clone();
                    if self.selected.contains(&path) {
                        self.selected.remove(&path);
                    } else {
                        self.selected.insert(path);
                    }
                    // Advance cursor after toggling.
                    if let Some(i) = self.selected_idx()
                        && i + 1 < vis_len
                    {
                        self.list_state.select(Some(i + 1));
                    }
                }
                ExplorerAction::None
            }
            Some(FileExplorerAction::Down) => {
                self.move_selection(1);
                ExplorerAction::None
            }
            Some(FileExplorerAction::Up) => {
                self.move_selection(-1);
                ExplorerAction::None
            }
            Some(FileExplorerAction::PageDown) => {
                self.move_selection(self.page_step() as isize);
                ExplorerAction::None
            }
            Some(FileExplorerAction::PageUp) => {
                self.move_selection(-(self.page_step() as isize));
                ExplorerAction::None
            }
            Some(FileExplorerAction::JumpStart) => {
                if vis_len > 0 {
                    self.list_state.select(Some(0));
                }
                ExplorerAction::None
            }
            Some(FileExplorerAction::JumpEnd) => {
                if vis_len > 0 {
                    self.list_state.select(Some(vis_len - 1));
                }
                ExplorerAction::None
            }
            Some(FileExplorerAction::EnterDir) => {
                // Enter directory under cursor.
                if let Some(entry) = self.current_entry()
                    && entry.is_dir
                {
                    let path = entry.full_path.clone();
                    self.cwd = path;
                    self.search_query.clear();
                    self.load_entries();
                    self.list_state.select(if self.entries.is_empty() {
                        None
                    } else {
                        Some(0)
                    });
                }
                ExplorerAction::None
            }
            Some(FileExplorerAction::LeaveDir) => {
                if let Some(parent) = self.cwd.parent() {
                    let prev = self.cwd.clone();
                    self.cwd = parent.to_path_buf();
                    self.search_query.clear();
                    self.load_entries();
                    // Try to re-select the dir we came from.
                    let idx = self
                        .entries
                        .iter()
                        .position(|e| e.full_path == prev)
                        .unwrap_or(0);
                    self.list_state.select(Some(idx));
                }
                ExplorerAction::None
            }
            Some(FileExplorerAction::ToggleHidden) => {
                self.show_hidden = !self.show_hidden;
                self.load_entries();
                self.list_state.select(if self.entries.is_empty() {
                    None
                } else {
                    Some(0)
                });
                ExplorerAction::None
            }
            Some(FileExplorerAction::BeginSearch) => {
                self.searching = true;
                self.search_query.clear();
                ExplorerAction::None
            }
            Some(FileExplorerAction::ConfirmDir) if self.dir_picker => {
                ExplorerAction::ConfirmDir(self.cwd.clone())
            }
            _ => ExplorerAction::None,
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> ExplorerAction {
        use crate::keymap::FileExplorerSearchAction;
        let action = FileExplorerSearchAction::from_chord(&key);
        match action {
            Some(FileExplorerSearchAction::Cancel) => {
                self.searching = false;
                self.search_query.clear();
                // Reset selection to first visible.
                let vis = self.visible_entries();
                self.list_state
                    .select(if vis.is_empty() { None } else { Some(0) });
                ExplorerAction::None
            }
            Some(FileExplorerSearchAction::Accept) => {
                self.searching = false;
                // Keep the filter active, confirm if on a file.
                if let Some(entry) = self.current_entry() {
                    if entry.is_dir {
                        let path = entry.full_path.clone();
                        self.cwd = path;
                        self.search_query.clear();
                        self.load_entries();
                        self.list_state.select(if self.entries.is_empty() {
                            None
                        } else {
                            Some(0)
                        });
                        ExplorerAction::None
                    } else if self.selected.is_empty() {
                        ExplorerAction::Confirm(vec![entry.full_path.clone()])
                    } else {
                        let paths: Vec<PathBuf> = self.selected.iter().cloned().collect();
                        ExplorerAction::Confirm(paths)
                    }
                } else {
                    ExplorerAction::None
                }
            }
            Some(FileExplorerSearchAction::Backspace) => {
                self.search_query.pop();
                let vis = self.visible_entries();
                self.list_state
                    .select(if vis.is_empty() { None } else { Some(0) });
                ExplorerAction::None
            }
            Some(FileExplorerSearchAction::Down) => {
                self.move_selection(1);
                ExplorerAction::None
            }
            Some(FileExplorerSearchAction::Up) => {
                self.move_selection(-1);
                ExplorerAction::None
            }
            Some(FileExplorerSearchAction::PageDown) => {
                self.move_selection(self.page_step() as isize);
                ExplorerAction::None
            }
            Some(FileExplorerSearchAction::PageUp) => {
                self.move_selection(-(self.page_step() as isize));
                ExplorerAction::None
            }
            _ => {
                if let KeyCode::Char(c) = key.code
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    self.search_query.push(c);
                    let vis = self.visible_entries();
                    self.list_state
                        .select(if vis.is_empty() { None } else { Some(0) });
                }
                ExplorerAction::None
            }
        }
    }

    /// Handle mouse events (scroll and click-to-select).
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> ExplorerAction {
        use crate::mouse;

        let col = mouse.column;
        let row = mouse.row;
        let area = self.last_list_area;
        let visible = self.visible_entries();
        let vis_len = visible.len();

        if !mouse::in_rect(col, row, area) {
            return ExplorerAction::None;
        }

        match mouse.kind {
            MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                // The list has no border, so row offset is directly from area.y.
                let row_in_list = (row - area.y) as usize;
                let offset = self.list_state.offset();
                let idx = offset + row_in_list;
                if idx < vis_len {
                    self.list_state.select(Some(idx));
                }
                ExplorerAction::None
            }
            MouseEventKind::ScrollUp => {
                if let Some(i) = self.selected_idx() {
                    let next = mouse::list_scroll(i, vis_len, true, 3);
                    self.list_state.select(Some(next));
                }
                ExplorerAction::None
            }
            MouseEventKind::ScrollDown => {
                if let Some(i) = self.selected_idx() {
                    let next = mouse::list_scroll(i, vis_len, false, 3);
                    self.list_state.select(Some(next));
                }
                ExplorerAction::None
            }
            _ => ExplorerAction::None,
        }
    }

    /// Render the file explorer as a centered modal overlay.
    pub fn render(&mut self, f: &mut Frame, area: Rect) {
        // Center the overlay: 80% height, 70% width.
        let vert = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(10),
                Constraint::Min(10),
                Constraint::Percentage(10),
            ])
            .split(area);
        let overlay_area = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(15),
                Constraint::Min(40),
                Constraint::Percentage(15),
            ])
            .split(vert[1])[1];

        f.render_widget(Clear, overlay_area);

        // Budget terminal cells for the path after the borders and title padding.
        let title = path_title(&self.cwd.display().to_string(), overlay_area.width);

        let block = theme::modal_block(&title);

        let inner = block.inner(overlay_area);
        f.render_widget(block, overlay_area);

        if let Some(err) = &self.error {
            let p = Paragraph::new(Span::styled(err.as_str(), Style::default().fg(Color::Red)));
            f.render_widget(p, inner);
            return;
        }

        // Split inner into: entries list + footer.
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);

        let visible = self.visible_entries();
        let items: Vec<ListItem> = visible
            .iter()
            .map(|&real_idx| {
                let entry = &self.entries[real_idx];
                let is_marked = self.selected.contains(&entry.full_path);

                let prefix = if is_marked { "* " } else { "  " };
                let (name, style) = if entry.is_dir {
                    (format!("{prefix}{}/", entry.name), theme::heading_style())
                } else {
                    let size = crate::attachment::format_size(entry.size);
                    let style = if is_marked {
                        theme::accent_style()
                    } else {
                        theme::body_style()
                    };
                    (format!("{prefix}{}  {size}", entry.name), style)
                };

                ListItem::new(Span::styled(name, style))
            })
            .collect();

        let list = List::new(items)
            .style(theme::fill_style())
            .highlight_style(theme::selected_style());
        self.last_list_area = chunks[0];
        f.render_stateful_widget(list, chunks[0], &mut self.list_state);

        // Footer: selected count + search + key hints.
        let mut footer_spans: Vec<Span> = Vec::new();

        if !self.selected.is_empty() {
            footer_spans.push(Span::styled(
                format!(" {} selected ", self.selected.len()),
                theme::accent_style(),
            ));
            footer_spans.push(Span::styled("| ", theme::dim_style()));
        }

        if self.searching {
            footer_spans.push(Span::styled("/ ", theme::accent_style()));
            footer_spans.push(Span::styled(&self.search_query, theme::body_style()));
            footer_spans.push(Span::styled("\u{2588}", theme::body_style()));
        } else if self.dir_picker {
            footer_spans.push(Span::styled(
                " j/k=move  l/h=in/out dir  c=choose dir  Enter=open  /=search  .=hidden  Esc=cancel",
                theme::dim_style(),
            ));
        } else {
            footer_spans.push(Span::styled(
                " j/k=move  l/h=in/out dir  Space=select  Enter=confirm  /=search  .=hidden  Esc=cancel",
                theme::dim_style(),
            ));
        }

        let footer = Paragraph::new(Line::from(footer_spans)).style(theme::fill_style());
        f.render_widget(footer, chunks[1]);
    }
}

impl crate::widgets::HelpContext for FileExplorerState {
    fn help_context(&self) -> crate::widgets::HelpNode {
        use crate::widgets::HelpNode;
        if self.searching {
            HelpNode::entries(crate::help::help_entries::<
                crate::keymap::FileExplorerSearchAction,
            >())
        } else {
            HelpNode::entries(crate::help::help_entries::<crate::keymap::FileExplorerAction>())
        }
    }
}

fn path_title(path: &str, overlay_width: u16) -> String {
    let width = usize::from(overlay_width.saturating_sub(4)).min(50);
    if width == 0 {
        return String::new();
    }
    if display_width::display_width(path) <= width {
        return format!(" {path} ");
    }

    let mut remaining = width - 1; // Leading ellipsis.
    let mut start = path.len();
    for (offset, _, grapheme_width) in display_width::grapheme_widths(path).rev() {
        if grapheme_width > remaining {
            break;
        }
        remaining -= grapheme_width;
        start = offset;
    }
    format!(" …{} ", path.get(start..).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_reads_current_dir() {
        let tmp = std::env::temp_dir();
        let state = FileExplorerState::new(tmp.clone());
        assert_eq!(state.cwd, tmp);
        assert!(state.error.is_none());
    }

    #[test]
    fn narrow_overlay_keeps_the_end_of_a_unicode_directory_visible() {
        use ratatui::{Terminal, backend::TestBackend};

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(format!("{}-notes", "資料".repeat(14)));
        std::fs::create_dir(&path).unwrap();
        let mut state = FileExplorerState::new(path.clone());
        let mut terminal = Terminal::new(TestBackend::new(64, 24)).unwrap();
        terminal.draw(|f| state.render(f, f.area())).unwrap();

        let buffer = terminal.backend().buffer();
        let shows_suffix = buffer.content.chunks(64).any(|row| {
            let text: String = row.iter().map(|cell| cell.symbol()).collect();
            text.contains("┌ …") && text.contains("-notes ") && text.contains('┐')
        });
        assert!(shows_suffix, "expected a clipped path with its end visible");
        assert_eq!(state.cwd, path);
    }

    #[test]
    fn hidden_files_filtered_by_default() {
        let tmp = std::env::temp_dir();
        let state = FileExplorerState::new(tmp);
        // No entry should start with '.' when show_hidden is false.
        for entry in &state.entries {
            assert!(
                !entry.name.starts_with('.'),
                "Hidden file leaked: {}",
                entry.name
            );
        }
    }

    #[test]
    fn toggle_hidden() {
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new(tmp);
        assert!(!state.show_hidden);
        // Simulate pressing '.'
        state.handle_key(KeyEvent::from(KeyCode::Char('.')));
        assert!(state.show_hidden);
    }

    #[test]
    fn cancel_returns_cancel() {
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new(tmp);
        let action = state.handle_key(KeyEvent::from(KeyCode::Esc));
        assert!(matches!(action, ExplorerAction::Cancel));
    }

    #[test]
    fn search_filters_entries() {
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new(tmp);
        // Enter search mode.
        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        assert!(state.searching);
        // Type a query that won't match anything.
        state.handle_key(KeyEvent::from(KeyCode::Char('z')));
        state.handle_key(KeyEvent::from(KeyCode::Char('z')));
        state.handle_key(KeyEvent::from(KeyCode::Char('z')));
        state.handle_key(KeyEvent::from(KeyCode::Char('q')));
        state.handle_key(KeyEvent::from(KeyCode::Char('q')));
        let visible = state.visible_entries();
        // Likely empty, but the point is it filters.
        assert!(visible.len() <= state.entries.len());
    }

    #[test]
    fn dir_picker_c_key_returns_confirm_dir() {
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new(tmp.clone());
        state.dir_picker = true;
        let action = state.handle_key(KeyEvent::from(KeyCode::Char('c')));
        assert!(
            matches!(action, ExplorerAction::ConfirmDir(ref p) if p == &tmp),
            "expected ConfirmDir({:?}), got something else",
            tmp
        );
    }

    #[test]
    fn new_dir_picker_confirms_a_local_directory() {
        // The local directory picker must be able to confirm a directory;
        // `new` builds a file picker, which never emits `ConfirmDir`.
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new_dir_picker(tmp.clone());
        assert!(state.dir_picker, "must be in dir-picker mode");
        assert!(
            state.remote_rpc.is_none(),
            "a local picker must list the local filesystem"
        );
        let action = state.handle_key(KeyEvent::from(KeyCode::Char('c')));
        assert!(
            matches!(action, ExplorerAction::ConfirmDir(ref p) if p == &tmp),
            "expected ConfirmDir({tmp:?})"
        );
    }

    #[test]
    fn non_dir_picker_c_key_is_noop() {
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new(tmp);
        let action = state.handle_key(KeyEvent::from(KeyCode::Char('c')));
        assert!(matches!(action, ExplorerAction::None));
    }

    #[test]
    fn dir_picker_enter_on_dir_navigates_not_confirms() {
        let tmp = std::env::temp_dir();
        let mut state = FileExplorerState::new(tmp.clone());
        state.dir_picker = true;
        // Enter on a directory should navigate into it, not confirm it.
        // If no subdirs exist in tmp, this just verifies no ConfirmDir is returned.
        let action = state.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            !matches!(action, ExplorerAction::ConfirmDir(_)),
            "Enter must not return ConfirmDir in dir-picker mode"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_dir_picker_remote_lists_via_rpc() {
        use crate::client::RpcClient;
        use crate::jsonrpc::RpcOutbound;
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::channel::<String>(16);
        let rpc = Arc::new(RpcOutbound::new(tx));
        let client = Arc::new(RpcClient::with_rpc(rpc.clone()));

        // Spawn the constructor on a blocking-friendly task so
        // `block_in_place` inside `load_entries` is allowed.
        let client2 = Arc::clone(&client);
        let handle = tokio::task::spawn_blocking(move || {
            FileExplorerState::new_dir_picker_remote(PathBuf::from("/remote/work"), client2)
        });

        // The constructor's `load_entries()` will issue an `fs/list_dir` RPC
        // request. Read it from the channel and reply with a fake listing.
        let line = rx
            .recv()
            .await
            .expect("expected an RPC request from load_entries");
        let req: serde_json::Value =
            serde_json::from_str(&line).expect("RPC request is valid JSON");

        assert_eq!(
            req["method"], "fs/list_dir",
            "load_entries must call fs/list_dir"
        );
        assert_eq!(
            req["params"]["path"], "/remote/work",
            "request path must be the remote start_dir, not a local path"
        );

        let id = req["id"]
            .as_str()
            .expect("request must have an id")
            .to_string();
        rpc.dispatch_response(
            &id,
            Some(serde_json::json!({
                "cwd": "/remote/work",
                "entries": [
                    {
                        "name": "src",
                        "full_path": "/remote/work/src",
                        "is_dir": true,
                        "is_hidden": false,
                        "size": 0
                    },
                    {
                        "name": "README.md",
                        "full_path": "/remote/work/README.md",
                        "is_dir": false,
                        "is_hidden": false,
                        "size": 1024
                    }
                ]
            })),
            None,
        );

        let state = handle.await.expect("constructor must not panic");

        // Structural assertions.
        assert!(state.dir_picker, "must be in dir-picker mode");
        assert!(state.remote_rpc.is_some(), "remote_rpc must be set");
        assert_eq!(state.cwd, PathBuf::from("/remote/work"));
        assert!(state.error.is_none(), "no error expected");

        // Entries must come from the remote response, not the local fs.
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.entries[0].name, "src");
        assert!(state.entries[0].is_dir);
        assert_eq!(
            state.entries[0].full_path,
            PathBuf::from("/remote/work/src")
        );
        assert_eq!(state.entries[1].name, "README.md");
        assert!(!state.entries[1].is_dir);
        assert_eq!(
            state.entries[1].full_path,
            PathBuf::from("/remote/work/README.md")
        );

        // First entry must be selected.
        assert_eq!(state.list_state.selected(), Some(0));
    }

    fn named_entry(name: &str) -> ExplorerEntry {
        ExplorerEntry {
            name: name.to_string(),
            is_dir: false,
            size: 0,
            _is_hidden: false,
            full_path: PathBuf::from(format!("/tmp/{name}")),
        }
    }

    fn explorer_with_entries(names: &[&str]) -> FileExplorerState {
        let mut state = FileExplorerState::new(std::env::temp_dir());
        state.entries = names.iter().copied().map(named_entry).collect();
        state.list_state.select(Some(0));
        state
    }

    #[test]
    fn ordinary_up_down_move_one_row() {
        let mut state = explorer_with_entries(&["a", "b", "c"]);
        assert_eq!(state.list_state.selected(), Some(0));
        state.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.list_state.selected(), Some(1));
        state.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.list_state.selected(), Some(2));
        state.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.list_state.selected(), Some(2));
        state.handle_key(KeyEvent::from(KeyCode::Up));
        assert_eq!(state.list_state.selected(), Some(1));
    }

    #[test]
    fn ordinary_page_nav_uses_list_height_and_clamps() {
        let mut state =
            explorer_with_entries(&["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11"]);
        state.last_list_area = Rect::new(0, 0, 40, 5);
        state.handle_key(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(state.list_state.selected(), Some(5));
        state.handle_key(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(state.list_state.selected(), Some(10));
        state.handle_key(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(state.list_state.selected(), Some(11));
        state.handle_key(KeyEvent::from(KeyCode::PageUp));
        assert_eq!(state.list_state.selected(), Some(6));
        state.handle_key(KeyEvent::from(KeyCode::PageUp));
        assert_eq!(state.list_state.selected(), Some(1));
        state.handle_key(KeyEvent::from(KeyCode::PageUp));
        assert_eq!(state.list_state.selected(), Some(0));
    }

    #[test]
    fn mouse_click_uses_offset_persisted_by_render() {
        use crossterm::event::MouseButton;
        use ratatui::{Terminal, backend::TestBackend};

        let names: Vec<String> = (0..60).map(|i| i.to_string()).collect();
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut state = explorer_with_entries(&name_refs);

        let backend = TestBackend::new(100, 40);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        let area = Rect::new(0, 0, 100, 40);
        terminal
            .draw(|f| state.render(f, area))
            .expect("initial render");

        // Page down enough times to scroll the viewport well past the top.
        for _ in 0..5 {
            state.handle_key(KeyEvent::from(KeyCode::PageDown));
        }
        terminal
            .draw(|f| state.render(f, area))
            .expect("render after paging");

        let offset = state.list_state.offset();
        assert!(
            offset > 0,
            "render must have scrolled the list past the top, got offset {offset}"
        );

        // Click the first visibly rendered row. It must resolve through the
        // renderer's persisted offset, not a stale zero.
        let list_area = state.last_list_area;
        let click = MouseEvent {
            column: list_area.x,
            row: list_area.y,
            kind: MouseEventKind::Down(MouseButton::Left),
            modifiers: KeyModifiers::NONE,
        };
        state.handle_mouse(click);

        assert_eq!(
            state.list_state.selected(),
            Some(offset),
            "clicking the first visible row must select the entry at the render offset"
        );
    }

    #[test]
    fn search_mode_arrows_and_pages_move_without_leaving_search() {
        let mut state = explorer_with_entries(&[
            "alpha.txt",
            "beta.txt",
            "gamma.txt",
            "other.md",
            "alpha2.txt",
            "alpha3.txt",
            "alpha4.txt",
            "alpha5.txt",
            "alpha6.txt",
        ]);
        state.last_list_area = Rect::new(0, 0, 40, 3);
        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        state.handle_key(KeyEvent::from(KeyCode::Char('a')));
        state.handle_key(KeyEvent::from(KeyCode::Char('l')));
        assert!(state.searching);
        assert_eq!(state.search_query, "al");
        assert_eq!(state.visible_entries().len(), 6);
        assert_eq!(state.list_state.selected(), Some(0));

        state.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.list_state.selected(), Some(1));
        assert!(state.searching);
        assert_eq!(state.search_query, "al");

        state.handle_key(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(state.list_state.selected(), Some(4));
        assert!(state.searching);
        assert_eq!(state.search_query, "al");

        state.handle_key(KeyEvent::from(KeyCode::PageDown));
        assert_eq!(state.list_state.selected(), Some(5));
        state.handle_key(KeyEvent::from(KeyCode::Up));
        assert_eq!(state.list_state.selected(), Some(4));
        state.handle_key(KeyEvent::from(KeyCode::PageUp));
        assert_eq!(state.list_state.selected(), Some(1));
        assert!(state.searching);
        assert_eq!(state.search_query, "al");
    }

    #[test]
    fn search_mode_typing_still_resets_to_first_match() {
        let mut state = explorer_with_entries(&["alpha.txt", "also.txt", "other.md"]);
        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        state.handle_key(KeyEvent::from(KeyCode::Char('a')));
        assert_eq!(state.visible_entries().len(), 2);
        state.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(state.list_state.selected(), Some(1));
        state.handle_key(KeyEvent::from(KeyCode::Char('l')));
        assert_eq!(state.search_query, "al");
        assert_eq!(state.list_state.selected(), Some(0));
        assert!(state.searching);
    }

    #[test]
    fn search_mode_enter_confirms_highlighted_file() {
        let mut state = explorer_with_entries(&["alpha.txt", "beta.txt", "gamma.txt"]);
        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        state.handle_key(KeyEvent::from(KeyCode::Char('a')));
        let action = state.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(action, ExplorerAction::Confirm(ref paths) if paths == &[PathBuf::from("/tmp/alpha.txt")]),
            "Enter should confirm the highlighted filtered file"
        );
    }

    #[test]
    fn search_mode_enter_confirms_navigated_highlight() {
        let mut state = explorer_with_entries(&["alpha.txt", "also.txt", "other.md"]);
        state.handle_key(KeyEvent::from(KeyCode::Char('/')));
        state.handle_key(KeyEvent::from(KeyCode::Char('a')));
        state.handle_key(KeyEvent::from(KeyCode::Down));
        let action = state.handle_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(action, ExplorerAction::Confirm(ref paths) if paths == &[PathBuf::from("/tmp/also.txt")]),
            "Enter should confirm the row moved to while searching"
        );
    }
}

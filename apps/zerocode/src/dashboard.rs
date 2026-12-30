use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{List, ListItem, ListState, Paragraph, Wrap},
};

use std::sync::Arc;

use crate::chat::FocusedRuntimeContext;
use crate::client::{
    AgentStatusEntry, CostSummaryResult, CronJobEntry, CronRunEntry, CronSchedule,
    CronTriggerResult, MemoryEntryResult, MessageEntry, OrgCost, RpcClient, SessionEntry,
    StatusResult, TuiListEntry,
};
use crate::mouse;
use crate::theme;
use crate::turn_status::TurnStatus;

// ── Constants ────────────────────────────────────────────────────

const POLL_INTERVAL_SECS: u64 = 5;

/// Page size for `session/messages` on detail-open. Pulls the
/// most-recent page only; the right-side detail pane shows the tail
/// of the conversation. Long sessions never load the full history.
const SESSION_MESSAGES_PAGE_SIZE: usize = 100;

/// Width at which the overview can put its two short panels side by side.
const OVERVIEW_TWO_COLUMN_MIN_WIDTH: u16 = 96;

struct CronTriggerUpdate {
    job_id: String,
    result: Result<CronTriggerResult, String>,
    jobs: Option<Vec<CronJobEntry>>,
    runs: Option<Result<Vec<CronRunEntry>, String>>,
}

struct AgentRenameState {
    from: String,
    buf: String,
}

#[derive(Clone, Copy)]
enum DashboardMessageLevel {
    Info,
    Warn,
    Error,
}

struct DashboardMessage {
    text: String,
    level: DashboardMessageLevel,
}

struct SessionKillUpdate {
    session_id: String,
    result: Result<crate::client::SessionKillResult, String>,
}

// ── Tab enum ─────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Sessions,
    Agents,
    Memories,
    Health,
    Cost,
    Cron,
}

const TABS: [Tab; 7] = [
    Tab::Overview,
    Tab::Sessions,
    Tab::Agents,
    Tab::Memories,
    Tab::Health,
    Tab::Cost,
    Tab::Cron,
];

impl Tab {
    fn fluent_key(self) -> &'static str {
        match self {
            Self::Overview => "zc-dashboard-tab-overview",
            Self::Sessions => "zc-dashboard-tab-sessions",
            Self::Agents => "zc-dashboard-tab-agents",
            Self::Memories => "zc-dashboard-tab-memories",
            Self::Health => "zc-dashboard-tab-health",
            Self::Cost => "zc-dashboard-tab-cost",
            Self::Cron => "zc-dashboard-tab-cron",
        }
    }
}

// ── Dashboard ────────────────────────────────────────────────────

pub(crate) struct Dashboard {
    rpc: Arc<RpcClient>,
    connect_label: String,
    insecure_tls: bool,
    tab: Tab,
    last_poll: Option<Instant>,
    // Data
    sessions: Vec<SessionEntry>,
    agents: Vec<AgentStatusEntry>,
    cost: Option<CostSummaryResult>,
    /// Per-period (day / month / quarter / YTD) cost summaries for the user's
    /// account, fetched on the Cost tab so the dashboard mirrors a typical CLI
    /// report's period breakdown. `(label, summary)`.
    cost_periods: Vec<(String, CostSummaryResult)>,
    /// Optional org-level billed snapshot (`cost/org`). Present only when the
    /// daemon has an `org_cost.json` (an integrator's external sync); `None`
    /// otherwise, so the organization row is simply omitted.
    cost_org: Option<OrgCost>,
    cost_org_error: Option<String>,
    cron_jobs: Vec<CronJobEntry>,
    cron_runs: Vec<CronRunEntry>,
    cron_runs_job_id: Option<String>,
    cron_runs_error: Option<String>,
    cron_trigger_job_id: Option<String>,
    cron_trigger_message: Option<String>,
    cron_trigger_inflight_job_id: Option<String>,
    cron_trigger_rx: Option<tokio::sync::mpsc::UnboundedReceiver<CronTriggerUpdate>>,
    memories: Vec<MemoryEntryResult>,
    memory_error: Option<String>,
    cost_error: Option<String>,
    sessions_loaded: bool,
    memory_detail: Option<MemoryEntryResult>,
    /// Key of the entry whose detail is currently being fetched or
    /// shown. Used to drop stale `memory/get` responses when the
    /// selection moves before the daemon answers.
    memory_detail_key: Option<String>,
    tuis: Vec<TuiListEntry>,
    // Session messages (loaded on demand)
    session_messages: Vec<MessageEntry>,
    session_messages_id: Option<String>,
    /// Total persisted messages for the currently-loaded session, as
    /// reported by `session/messages`. Pairs with
    /// `session_messages_start` to label the right-pane scrollback
    /// affordance once it lands.
    session_messages_total: usize,
    /// Index of `session_messages[0]` in the full persisted history.
    session_messages_start: usize,
    session_kill_message: Option<DashboardMessage>,
    /// Session that owns `session_kill_message`; never render one session's
    /// lifecycle outcome in another session's detail pane.
    session_kill_message_id: Option<String>,
    session_kill_inflight_id: Option<String>,
    session_kill_rx: Option<tokio::sync::mpsc::UnboundedReceiver<SessionKillUpdate>>,
    // List states
    session_state: ListState,
    agent_state: ListState,
    memory_state: ListState,
    cron_state: ListState,
    health_scroll: u16,
    cost_scroll: u16,
    /// First visible row of the Overview status box when it is taller than
    /// the space it gets; clamped on every draw.
    overview_scroll: u16,
    // Detail pane
    detail_open: bool,
    detail_scroll: u16,
    detail_pct: u16,
    // Search / filter
    search_active: bool,
    search_buf: String,
    search_query: String,
    search_query_saved: String, // saved on search entry for Esc restore
    agent_rename: Option<AgentRenameState>,
    agent_rename_message: Option<DashboardMessage>,
    // Layout tracking for mouse
    tab_area: Rect,
    list_area: Rect,
    overview_agents_area: Rect,
    overview_status_area: Rect,
    agent_alias_rename_area: Option<Rect>,
    detail_area: Option<Rect>,
    double_click: mouse::DoubleClickTracker,
}

impl Dashboard {
    pub(crate) fn new(rpc: Arc<RpcClient>, connect_label: &str, insecure_tls: bool) -> Self {
        Self {
            rpc,
            connect_label: connect_label.to_string(),
            insecure_tls,
            tab: Tab::Overview,
            last_poll: None,
            sessions: Vec::new(),
            agents: Vec::new(),
            cost: None,
            cost_periods: Vec::new(),
            cost_org: None,
            cost_org_error: None,
            cron_jobs: Vec::new(),
            cron_runs: Vec::new(),
            cron_runs_job_id: None,
            cron_runs_error: None,
            cron_trigger_job_id: None,
            cron_trigger_message: None,
            cron_trigger_inflight_job_id: None,
            cron_trigger_rx: None,
            memories: Vec::new(),
            memory_error: None,
            cost_error: None,
            sessions_loaded: false,
            memory_detail: None,
            memory_detail_key: None,
            tuis: Vec::new(),
            session_messages: Vec::new(),
            session_messages_id: None,
            session_messages_total: 0,
            session_messages_start: 0,
            session_kill_message: None,
            session_kill_message_id: None,
            session_kill_inflight_id: None,
            session_kill_rx: None,
            session_state: ListState::default(),
            agent_state: ListState::default(),
            memory_state: ListState::default(),
            cron_state: ListState::default(),
            health_scroll: 0,
            cost_scroll: 0,
            overview_scroll: 0,
            detail_open: false,
            detail_scroll: 0,
            detail_pct: 50,
            search_active: false,
            search_buf: String::new(),
            search_query: String::new(),
            search_query_saved: String::new(),
            agent_rename: None,
            agent_rename_message: None,
            tab_area: Rect::default(),
            list_area: Rect::default(),
            overview_agents_area: Rect::default(),
            overview_status_area: Rect::default(),
            agent_alias_rename_area: None,
            detail_area: None,
            double_click: mouse::DoubleClickTracker::new(),
        }
    }

    pub(crate) async fn init(&mut self) -> anyhow::Result<()> {
        self.poll_data().await;
        Ok(())
    }

    /// Called on every tick from the app event loop.
    pub(crate) async fn tick(&mut self) {
        let should_poll = self
            .last_poll
            .map(|t| t.elapsed().as_secs() >= POLL_INTERVAL_SECS)
            .unwrap_or(true);
        if should_poll {
            self.poll_data().await;
        }
    }

    pub(crate) fn on_pane_blur(&mut self) {
        self.agent_rename = None;
        self.agent_rename_message = None;
        self.agent_alias_rename_area = None;
    }

    /// Drop data fetched from the daemon as soon as its transport closes.
    /// Local UI state such as the active tab and search query is preserved.
    pub(crate) fn invalidate_daemon_data(&mut self) {
        self.sessions.clear();
        self.agents.clear();
        self.cost = None;
        self.cost_periods.clear();
        self.cost_org = None;
        self.cost_org_error = None;
        self.cron_jobs.clear();
        self.cron_runs.clear();
        self.cron_runs_job_id = None;
        self.cron_runs_error = None;
        self.cron_trigger_job_id = None;
        self.cron_trigger_message = None;
        self.cron_trigger_inflight_job_id = None;
        self.cron_trigger_rx = None;
        self.memories.clear();
        self.memory_error = None;
        self.cost_error = None;
        self.sessions_loaded = false;
        self.memory_detail = None;
        self.memory_detail_key = None;
        self.tuis.clear();
        self.session_messages.clear();
        self.session_messages_id = None;
        self.session_messages_total = 0;
        self.session_messages_start = 0;
        self.session_kill_message = None;
        self.session_kill_message_id = None;
        self.session_kill_inflight_id = None;
        self.session_kill_rx = None;
        self.session_state.select(None);
        self.agent_state.select(None);
        self.memory_state.select(None);
        self.cron_state.select(None);
        self.detail_open = false;
        self.detail_scroll = 0;
    }

    async fn poll_data(&mut self) {
        self.last_poll = Some(Instant::now());

        // Fetch tab-specific data
        match self.tab {
            Tab::Overview => {
                match self.rpc.cost_query(None).await {
                    Ok(c) => {
                        self.cost = Some(c);
                        self.cost_error = None;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("not available") {
                            self.cost_error =
                                Some(crate::i18n::t("zc-dashboard-cost-not-available"));
                        } else {
                            self.cost_error = Some(msg);
                        }
                    }
                }
                match self.rpc.agents_status().await {
                    Ok(a) => self.agents = a.agents,
                    Err(_) => self.invalidate_agent_profiles(),
                }
                if let Ok(t) = self.rpc.tui_list().await {
                    self.tuis = t.tuis;
                }
            }
            Tab::Sessions => {
                // Pass search query for server-side FTS when active.
                let query = if self.search_query.is_empty() {
                    None
                } else {
                    Some(self.search_query.as_str())
                };
                if let Ok(s) = self.rpc.session_list(query).await {
                    self.sessions = s.sessions;
                    self.sessions_loaded = true;
                }
            }
            Tab::Agents => match self.rpc.agents_status().await {
                Ok(a) => self.agents = a.agents,
                Err(_) => self.invalidate_agent_profiles(),
            },
            Tab::Memories => {
                // Use search endpoint when a query is active, list otherwise.
                let result = if !self.search_query.is_empty() {
                    self.rpc
                        .memory_search(&self.search_query, 200)
                        .await
                        .map(|r| r.entries)
                } else {
                    self.rpc.memory_list(None).await.map(|r| r.entries)
                };
                match result {
                    Ok(mut entries) => {
                        // Sort newest-first by timestamp.
                        entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
                        self.memories = entries;
                        self.memory_error = None;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("not available") {
                            self.memory_error =
                                Some(crate::i18n::t("zc-dashboard-memory-not-configured"));
                        } else {
                            self.memory_error = Some(msg);
                        }
                    }
                }
            }
            Tab::Health => {} // health already fetched above
            Tab::Cost => {
                match self.rpc.cost_query(None).await {
                    Ok(c) => {
                        self.cost = Some(c);
                        self.cost_error = None;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("not available") {
                            self.cost_error =
                                Some(crate::i18n::t("zc-dashboard-cost-not-available"));
                        } else {
                            self.cost_error = Some(msg);
                        }
                    }
                }
                // Day / month / quarter / YTD windows for the user's account,
                // mirroring a typical CLI report. Best-effort per window.
                let mut periods = Vec::new();
                for (label, from, to) in cost_period_windows() {
                    if let Ok(c) = self.rpc.cost_query_window(&from, &to, None).await {
                        periods.push((label, c));
                    }
                }
                self.cost_periods = periods;
                match self.rpc.cost_org().await {
                    Ok(org) => {
                        self.cost_org = org;
                        self.cost_org_error = None;
                    }
                    Err(_e) => {
                        self.cost_org = None;
                        self.cost_org_error = Some(crate::i18n::t("zc-dashboard-cost-org-error"));
                    }
                }
            }
            Tab::Cron => {
                if let Ok(c) = self.rpc.cron_list().await {
                    self.cron_jobs = c.jobs;
                    if self.detail_open {
                        self.load_cron_runs().await;
                    }
                }
            }
        }
    }

    fn invalidate_agent_profiles(&mut self) {
        for agent in &mut self.agents {
            agent.runtime_profile = None;
        }
    }

    /// Fetch session messages for the currently selected session.
    async fn load_session_messages(&mut self) {
        let Some(idx) = self.selected_session_index() else {
            return;
        };
        let sid = &self.sessions[idx].session_id;
        if self.session_messages_id.as_deref() == Some(sid) {
            return; // already loaded
        }
        let sid = sid.clone();
        // Load only the most-recent page on detail-open. Older
        // pages can be paged in if the session view ever grows a
        // scrollback affordance; for now the right-side detail
        // pane shows the tail of the conversation.
        if let Ok(result) = self
            .rpc
            .session_messages_page(&sid, Some(SESSION_MESSAGES_PAGE_SIZE), None)
            .await
        {
            self.session_messages = result.messages;
            self.session_messages_total = result.total;
            self.session_messages_start = result.start;
            self.session_messages_id = Some(sid);
        }
    }

    // ── Drawing ──────────────────────────────────────────────────

    pub(crate) fn draw(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        status: Option<&StatusResult>,
        health: Option<&serde_json::Value>,
        code_cwd: Option<&str>,
        chat_cwd: Option<&str>,
        code_context: Option<FocusedRuntimeContext<'_>>,
        chat_context: Option<FocusedRuntimeContext<'_>>,
        sessions: &[(TurnStatus, String)],
    ) {
        self.drain_cron_trigger_updates();
        self.drain_session_kill_updates();

        // Clear stale data when disconnected so panels don't show
        // ghost entries from a previous daemon lifetime.
        if matches!(
            self.rpc.connection_state(),
            crate::client::ConnectionState::Disconnected { .. }
        ) {
            self.tuis.clear();
            self.invalidate_agent_profiles();
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // tab bar
                Constraint::Length(1), // status line
                Constraint::Min(0),    // content
                Constraint::Length(1), // footer
            ])
            .split(area);

        self.tab_area = chunks[0];
        self.draw_tab_bar(frame, chunks[0]);
        self.draw_status_line(frame, chunks[1]);

        match self.tab {
            Tab::Overview => self.draw_overview(
                frame,
                chunks[2],
                status,
                health,
                code_cwd,
                chat_cwd,
                code_context,
                chat_context,
                sessions,
            ),
            Tab::Sessions => self.draw_sessions(frame, chunks[2]),
            Tab::Agents => self.draw_agents(frame, chunks[2]),
            Tab::Memories => self.draw_memories(frame, chunks[2]),
            Tab::Health => self.draw_health(frame, chunks[2], health),
            Tab::Cost => self.draw_cost(frame, chunks[2]),
            Tab::Cron => self.draw_cron(frame, chunks[2]),
        }

        // Footer: ?=help hint at bottom-left.
        frame.render_widget(
            Paragraph::new(Span::styled(mouse::HELP_HINT, theme::dim_style())),
            chunks[3],
        );
    }

    fn draw_tab_bar(&self, frame: &mut ratatui::Frame, area: Rect) {
        let mut spans = Vec::new();
        for (i, tab) in TABS.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw(theme::TAB_GAP));
            }
            let style = theme::subtab_style(*tab == self.tab);
            spans.push(Span::styled(crate::i18n::t(tab.fluent_key()), style));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_status_line(&self, frame: &mut ratatui::Frame, area: Rect) {
        let help: String = if self.search_active || self.agent_rename.is_some() {
            format!(
                "Enter:{apply}  Esc:{cancel}",
                apply = if self.agent_rename.is_some() {
                    crate::i18n::t("zc-dashboard-agent-rename-action-apply")
                } else {
                    crate::i18n::t("zc-dashboard-search-action-apply")
                },
                cancel = if self.agent_rename.is_some() {
                    crate::i18n::t("zc-dashboard-agent-rename-action-cancel")
                } else {
                    crate::i18n::t("zc-dashboard-search-action-cancel")
                },
            )
        } else if self.tab == Tab::Agents {
            let key =
                crate::keymap::action_key_labels(crate::keymap::DashboardTabAction::RenameAgent)
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "e".to_string());
            format!("{key}:{}", crate::i18n::t("zc-dashboard-agent-rename-hint"))
        } else {
            String::new()
        };

        let line = if let Some(rename) = &self.agent_rename {
            let mut spans = vec![
                Span::styled(
                    crate::i18n::t("zc-dashboard-agent-rename-prefix"),
                    theme::accent_style(),
                ),
                Span::styled(" ", theme::dim_style()),
                Span::styled(&rename.from, theme::body_style()),
                Span::styled(" -> ", theme::dim_style()),
                Span::styled(&rename.buf, theme::input_style()),
                Span::styled("\u{2588} ", theme::accent_style()),
                Span::styled(help, theme::dim_style()),
            ];
            if let Some(message) = &self.agent_rename_message {
                let style = match message.level {
                    DashboardMessageLevel::Info => theme::dim_style(),
                    DashboardMessageLevel::Warn | DashboardMessageLevel::Error => {
                        theme::warn_style()
                    }
                };
                spans.push(Span::styled("  ", theme::dim_style()));
                spans.push(Span::styled(&message.text, style));
            }
            Line::from(spans)
        } else if self.search_active {
            Line::from(vec![
                Span::styled(" /", theme::accent_style()),
                Span::styled(&self.search_buf, theme::input_style()),
                Span::styled("\u{2588}", theme::accent_style()),
            ])
        } else {
            let mut spans = Vec::new();
            if !self.search_query.is_empty() {
                spans.push(Span::styled(
                    crate::i18n::t("zc-dashboard-search-prefix"),
                    theme::dim_style(),
                ));
                spans.push(Span::styled(&self.search_query, theme::accent_style()));
                spans.push(Span::styled(" ", theme::dim_style()));
            }
            if self.tab == Tab::Agents
                && let Some(message) = &self.agent_rename_message
            {
                let style = match message.level {
                    DashboardMessageLevel::Info => theme::dim_style(),
                    DashboardMessageLevel::Warn | DashboardMessageLevel::Error => {
                        theme::warn_style()
                    }
                };
                spans.push(Span::styled(&message.text, style));
                spans.push(Span::styled(" ", theme::dim_style()));
            }
            if let Some(message) = self.session_kill_message_for_status_line() {
                let style = match message.level {
                    DashboardMessageLevel::Info => theme::dim_style(),
                    DashboardMessageLevel::Warn | DashboardMessageLevel::Error => {
                        theme::warn_style()
                    }
                };
                spans.push(Span::styled(&message.text, style));
                spans.push(Span::styled(" ", theme::dim_style()));
            }
            spans.push(Span::styled(help, theme::dim_style()));
            Line::from(spans)
        };

        frame.render_widget(Paragraph::new(line), area);
    }

    // ── Overview tab ─────────────────────────────────────────────

    fn draw_overview(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        status: Option<&StatusResult>,
        health: Option<&serde_json::Value>,
        code_cwd: Option<&str>,
        chat_cwd: Option<&str>,
        code_context: Option<FocusedRuntimeContext<'_>>,
        chat_context: Option<FocusedRuntimeContext<'_>>,
        sessions: &[(TurnStatus, String)],
    ) {
        let status_lines = status.map(|s| {
            overview_status_lines(
                &self.connect_label,
                self.insecure_tls,
                s,
                health,
                code_cwd,
                chat_cwd,
                code_context,
                chat_context,
                sessions,
                &self.agents,
            )
        });
        let line_count =
            u16::try_from(status_lines.as_ref().map_or(1, Vec::len)).unwrap_or(u16::MAX);
        // Two readable columns instead of three stacked slabs: the sidebar data
        // is short, so sharing a row keeps everything above the fold.
        let two_column = area.width >= OVERVIEW_TWO_COLUMN_MIN_WIDTH && area.height >= 10;
        // On compact screens both stacked lists need a heading and at
        // least one visible row. Keep excess status lines scrollable.
        let lower_min = if two_column { 3 } else { 6 };
        let status_height = line_count
            .saturating_add(2)
            .min(area.height.saturating_sub(lower_min).max(3));
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(status_height), Constraint::Min(0)])
            .split(area);
        let max_scroll = line_count.saturating_sub(status_height.saturating_sub(2));
        self.overview_scroll = self.overview_scroll.min(max_scroll);
        self.overview_status_area = rows[0];

        let status_block = theme::panel_block("Status");
        let inner = status_block.inner(rows[0]);
        frame.render_widget(status_block, rows[0]);

        if let Some(lines) = status_lines {
            frame.render_widget(
                Paragraph::new(lines).scroll((self.overview_scroll, 0)),
                inner,
            );
            crate::widgets::render_scroll_track(
                frame,
                inner,
                line_count.into(),
                self.overview_scroll.into(),
            );
        } else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-loading"),
                    theme::dim_style(),
                )),
                inner,
            );
        }

        let lower = if two_column {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(rows[1])
        } else {
            Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Fill(1), Constraint::Fill(1)])
                .split(rows[1])
        };
        self.draw_overview_agents(frame, lower[0]);
        self.draw_tuis_panel(frame, lower[1]);
    }

    fn draw_overview_agents(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let block = theme::drawer_block("Agents");
        let agents_inner = block.inner(area);
        self.overview_agents_area = area;
        frame.render_widget(block, area);

        if self.agents.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-no-agent"),
                    theme::dim_style(),
                )),
                agents_inner,
            );
            return;
        }

        let items: Vec<ListItem> = self
            .agents
            .iter()
            .map(|a| {
                let (dot, status_style) = if a.enabled {
                    ("\u{25cf} ", theme::status_ready_style())
                } else {
                    ("\u{25cb} ", theme::dim_style())
                };
                ListItem::new(Line::from(vec![
                    Span::styled(dot, status_style),
                    Span::styled(&a.alias, theme::body_style()),
                    Span::styled(
                        format!(
                            "  {} live · {} saved",
                            a.live_sessions, a.persisted_sessions
                        ),
                        theme::dim_style(),
                    ),
                ]))
            })
            .collect();

        frame.render_widget(List::new(items), agents_inner);
    }

    fn draw_tuis_panel(&self, frame: &mut ratatui::Frame, area: Rect) {
        let block = theme::panel_block(&format!("Connected TUIs ({})", self.tuis.len()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if self.tuis.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-no-tuis"),
                    theme::dim_style(),
                )),
                inner,
            );
            return;
        }

        let my_id = self.rpc.tui_id();
        let items: Vec<ListItem> = self
            .tuis
            .iter()
            .map(|t| {
                let is_me = my_id == Some(t.tui_id.as_str());
                let you_marker = if is_me { " (you)" } else { "" };
                let elapsed = format_relative_time(t.connected_at_unix);
                let id_style = if is_me {
                    theme::accent_style()
                } else {
                    theme::body_style()
                };
                let peer = if !t.peer_label.is_empty() {
                    format!(" [{}]", t.peer_label)
                } else if !t.transport.is_empty() {
                    format!(" [{}]", t.transport)
                } else {
                    String::new()
                };
                ListItem::new(Line::from(vec![
                    Span::styled("\u{25cf} ", theme::success_style()),
                    Span::styled(&t.tui_id, id_style),
                    Span::styled(peer, theme::dim_style()),
                    Span::styled(you_marker, theme::accent_style()),
                    Span::styled(format!("  {elapsed}"), theme::dim_style()),
                ]))
            })
            .collect();

        frame.render_widget(List::new(items), inner);
    }

    // ── Sessions tab ─────────────────────────────────────────────

    fn draw_sessions(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let filtered = self.filtered_session_indices();

        if self.detail_open {
            let list_pct = 100u16.saturating_sub(self.detail_pct);
            let hsplit = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(list_pct),
                    Constraint::Percentage(self.detail_pct),
                ])
                .split(area);
            self.draw_session_list(frame, hsplit[0], &filtered);
            self.draw_session_detail(frame, hsplit[1]);
            self.detail_area = Some(hsplit[1]);
        } else {
            self.detail_area = None;
            self.draw_session_list(frame, area, &filtered);
        }
    }

    fn draw_session_list(&mut self, frame: &mut ratatui::Frame, area: Rect, filtered: &[usize]) {
        self.list_area = area;
        let title = if self.sessions_loaded {
            format!("Sessions ({})", filtered.len())
        } else {
            "Sessions".to_string()
        };
        let block = theme::drawer_block(&title);
        let avail = usize::from(block.inner(area).width);
        let rows: Vec<(&str, &str, String, &str)> = filtered
            .iter()
            .map(|&i| {
                let s = &self.sessions[i];
                let agent = s.agent_alias.as_deref().unwrap_or("?");
                let name = s
                    .name
                    .as_deref()
                    .unwrap_or_else(|| short_session_id(&s.session_id));
                let msgs = format!("msgs:{}", s.message_count);
                (agent, name, msgs, s.last_activity.as_str())
            })
            .collect();
        let agent_nat = rows
            .iter()
            .map(|(a, _, _, _)| crate::display_width::display_width(a))
            .max()
            .unwrap_or(0)
            .max(1);
        let name_nat = rows
            .iter()
            .map(|(_, n, _, _)| crate::display_width::display_width(n))
            .max()
            .unwrap_or(0)
            .max(1);
        let msgs_nat = rows
            .iter()
            .map(|(_, _, m, _)| crate::display_width::display_width(m))
            .max()
            .unwrap_or(0);
        let act_nat = rows
            .iter()
            .map(|(_, _, _, a)| crate::display_width::display_width(a))
            .max()
            .unwrap_or(0);

        let gap = 2usize;
        let show_activity = act_nat > 0 && avail >= 48;
        let act_w = if show_activity {
            act_nat.min(20).min(avail / 4)
        } else {
            0
        };
        let core_avail = if show_activity {
            avail.saturating_sub(act_w + gap)
        } else {
            avail
        };
        let (name_w, agent_w, msgs_w) =
            budget_three_columns(core_avail, gap, name_nat, agent_nat, msgs_nat.max(1));

        let items: Vec<ListItem> = rows
            .iter()
            .map(|(agent, name, msgs, activity)| {
                let mut spans = vec![
                    Span::styled(fit_column(agent, agent_w), theme::accent_style()),
                    Span::raw("  "),
                    Span::styled(fit_column(name, name_w), theme::body_style()),
                    Span::raw("  "),
                ];
                if show_activity {
                    spans.push(Span::styled(fit_column(msgs, msgs_w), theme::dim_style()));
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        crate::widgets::truncate_to_width(activity, act_w),
                        theme::dim_style(),
                    ));
                } else {
                    spans.push(Span::styled(
                        crate::widgets::truncate_to_width(msgs, msgs_w),
                        theme::dim_style(),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let list = List::new(items)
            .block(block)
            .highlight_style(theme::selected_bg_style());

        crate::widgets::render_panel_list(frame, list, area, &mut self.session_state);
    }

    fn draw_session_detail(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let block = theme::panel_block("Session Detail");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let Some(idx) = self.selected_session_index() else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-no-session"),
                    theme::dim_style(),
                )),
                inner,
            );
            return;
        };

        let s = &self.sessions[idx];
        let mut lines = vec![
            detail_line("ID", &s.session_id),
            detail_line(&crate::i18n::t("zc-dashboard-detail-key"), &s.session_key),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-agent"),
                s.agent_alias.as_deref().unwrap_or("\u{2014}"),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-channel"),
                s.channel_id.as_deref().unwrap_or("\u{2014}"),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-name"),
                s.name.as_deref().unwrap_or("\u{2014}"),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-messages"),
                &s.message_count.to_string(),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-created"),
                &s.created_at,
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-activity"),
                &s.last_activity,
            ),
        ];

        if let Some(message) = self.session_kill_message_for_selected_session() {
            let style = match message.level {
                DashboardMessageLevel::Info => theme::dim_style(),
                DashboardMessageLevel::Warn | DashboardMessageLevel::Error => theme::warn_style(),
            };
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(message.text.clone(), style)));
        }

        // Show message history if loaded
        if self.session_messages_id.as_deref() == Some(&s.session_id) {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t_args(
                    "zc-dashboard-message-history",
                    &[("count", &self.session_messages.len().to_string())],
                ),
                theme::heading_style(),
            )));
            lines.push(Line::from(""));
            for msg in &self.session_messages {
                let role_style = match msg.role() {
                    crate::client::MessageRole::User => theme::user_label_style(),
                    crate::client::MessageRole::Assistant => theme::agent_label_style(),
                    crate::client::MessageRole::System => {
                        theme::dim_style().add_modifier(Modifier::BOLD)
                    }
                    crate::client::MessageRole::Other => {
                        theme::body_style().add_modifier(Modifier::BOLD)
                    }
                };
                lines.push(Line::from(Span::styled(
                    format!("[{}]", msg.role),
                    role_style,
                )));
                for l in msg.content.lines() {
                    lines.push(Line::from(Span::styled(l.to_string(), theme::body_style())));
                }
                lines.push(Line::from(""));
            }
            if self.session_messages.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no messages)",
                    theme::dim_style(),
                )));
            }
        } else {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-loading-messages"),
                theme::dim_style(),
            )));
        }

        crate::widgets::render_scrolled_lines(frame, inner, lines, &mut self.detail_scroll);
    }

    fn filtered_session_indices(&self) -> Vec<usize> {
        // Sessions use server-side FTS — the list from the daemon is
        // already filtered when a search query is active.
        (0..self.sessions.len()).collect()
    }

    fn selected_session_index(&self) -> Option<usize> {
        let filtered = self.filtered_session_indices();
        let sel = self.session_state.selected()?;
        filtered.get(sel).copied()
    }

    fn session_kill_message_for_selected_session(&self) -> Option<&DashboardMessage> {
        let selected_id = self
            .selected_session_index()
            .and_then(|idx| self.sessions.get(idx))
            .map(|session| session.session_id.as_str())?;
        (self.session_kill_message_id.as_deref() == Some(selected_id))
            .then_some(self.session_kill_message.as_ref())
            .flatten()
    }

    /// Detail feedback is scoped to its session. Route every result that is
    /// not currently displayable there to the status line, so completion,
    /// no-selection, and cross-selection feedback remains visible.
    fn session_kill_message_for_status_line(&self) -> Option<&DashboardMessage> {
        (self.tab == Tab::Sessions
            && !(self.detail_open && self.session_kill_message_for_selected_session().is_some()))
        .then_some(self.session_kill_message.as_ref())
        .flatten()
    }

    // ── Agents tab ───────────────────────────────────────────────

    fn draw_agents(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let filtered = self.filtered_agent_indices();

        if self.detail_open {
            let list_pct = 100u16.saturating_sub(self.detail_pct);
            let hsplit = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(list_pct),
                    Constraint::Percentage(self.detail_pct),
                ])
                .split(area);
            self.draw_agent_list(frame, hsplit[0], &filtered);
            self.draw_agent_detail(frame, hsplit[1]);
            self.detail_area = Some(hsplit[1]);
        } else {
            self.detail_area = None;
            self.agent_alias_rename_area = None;
            self.draw_agent_list(frame, area, &filtered);
        }
    }

    fn draw_agent_list(&mut self, frame: &mut ratatui::Frame, area: Rect, filtered: &[usize]) {
        self.list_area = area;
        let block = theme::drawer_block(&format!("Agents ({})", filtered.len()));
        let avail = usize::from(block.inner(area).width).saturating_sub(2);
        let enabled_label = crate::i18n::t("zc-dashboard-enabled");
        let disabled_label = crate::i18n::t("zc-dashboard-disabled");
        let rows: Vec<(&AgentStatusEntry, &str, String)> = filtered
            .iter()
            .map(|&i| {
                let a = &self.agents[i];
                let state = if a.enabled {
                    enabled_label.as_str()
                } else {
                    disabled_label.as_str()
                };
                let counts = format!(
                    "live: {}, persisted: {}",
                    a.live_sessions, a.persisted_sessions
                );
                (a, state, counts)
            })
            .collect();

        let alias_nat = rows
            .iter()
            .map(|(a, _, _)| crate::display_width::display_width(&a.alias))
            .max()
            .unwrap_or(0)
            .max(1);
        let state_nat = rows
            .iter()
            .map(|(_, s, _)| crate::display_width::display_width(s))
            .max()
            .unwrap_or(0)
            .max(1);
        let counts_nat = rows
            .iter()
            .map(|(_, _, c)| crate::display_width::display_width(c))
            .max()
            .unwrap_or(0)
            .max(1);
        let (alias_w, state_w, counts_w) =
            budget_three_columns(avail, 2, alias_nat, state_nat, counts_nat);

        let items: Vec<ListItem> = rows
            .iter()
            .map(|(a, state, counts)| {
                let status_style = if a.enabled {
                    theme::success_style()
                } else {
                    theme::status_error_style()
                };
                let dot = if a.enabled { "\u{25cf}" } else { "\u{25cb}" };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{dot} "), status_style),
                    Span::styled(fit_column(&a.alias, alias_w), theme::body_style()),
                    Span::raw("  "),
                    Span::styled(fit_column(state, state_w), status_style),
                    Span::raw("  "),
                    Span::styled(
                        crate::widgets::truncate_to_width(counts, counts_w),
                        theme::dim_style(),
                    ),
                ]))
            })
            .collect();

        let list = List::new(items)
            .block(block)
            .highlight_style(theme::selected_bg_style());

        crate::widgets::render_panel_list(frame, list, area, &mut self.agent_state);
    }

    fn draw_agent_detail(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.agent_alias_rename_area = None;
        let block = theme::panel_block("Agent Detail");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let Some(idx) = self.selected_agent_index() else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-no-agent"),
                    theme::dim_style(),
                )),
                inner,
            );
            return;
        };

        let a = &self.agents[idx];
        let mut lines = vec![
            detail_action_line(
                &crate::i18n::t("zc-dashboard-detail-alias"),
                &a.alias,
                &crate::i18n::t("zc-dashboard-agent-rename-hint"),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-enabled"),
                &if a.enabled {
                    crate::i18n::t("zc-dashboard-yes")
                } else {
                    crate::i18n::t("zc-dashboard-no")
                },
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-sessions"),
                &format!(
                    "{} live, {} persisted",
                    a.live_sessions, a.persisted_sessions
                ),
            ),
        ];
        if a.persisted_sessions > 0 {
            lines.push(detail_line(
                &crate::i18n::t("zc-dashboard-detail-persisted-sessions"),
                &a.persisted_sessions.to_string(),
            ));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            crate::i18n::t("zc-dashboard-section-channels"),
            theme::heading_style(),
        )));
        if a.channels.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (none configured)",
                theme::dim_style(),
            )));
        } else {
            for ch in &a.channels {
                lines.push(Line::from(vec![
                    Span::styled("  \u{2022} ", theme::accent_style()),
                    Span::styled(ch.to_string(), theme::body_style()),
                ]));
            }
        }

        crate::widgets::render_scrolled_lines(frame, inner, lines, &mut self.detail_scroll);
        if self.detail_scroll == 0 && inner.height > 0 {
            self.agent_alias_rename_area = Some(Rect::new(inner.x, inner.y, inner.width, 1));
        }
    }

    fn filtered_agent_indices(&self) -> Vec<usize> {
        self.agents
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                if self.search_query.is_empty() {
                    return true;
                }
                let q = self.search_query.to_lowercase();
                a.alias.to_lowercase().contains(&q)
                    || a.channels.iter().any(|c| c.to_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn selected_agent_index(&self) -> Option<usize> {
        let filtered = self.filtered_agent_indices();
        let sel = self.agent_state.selected()?;
        filtered.get(sel).copied()
    }

    // ── Memories tab ─────────────────────────────────────────────

    fn draw_memories(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        // Show error state when memory backend is unavailable.
        if let Some(ref err) = self.memory_error {
            let block = theme::panel_block("Memories");
            let inner = block.inner(area);
            frame.render_widget(block, area);
            frame.render_widget(
                Paragraph::new(err.as_str())
                    .style(theme::warn_style())
                    .wrap(Wrap { trim: true }),
                inner,
            );
            return;
        }

        let filtered = self.filtered_memory_indices();

        if self.detail_open {
            let list_pct = 100u16.saturating_sub(self.detail_pct);
            let hsplit = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(list_pct),
                    Constraint::Percentage(self.detail_pct),
                ])
                .split(area);
            self.draw_memory_list(frame, hsplit[0], &filtered);
            self.draw_memory_detail(frame, hsplit[1]);
            self.detail_area = Some(hsplit[1]);
        } else {
            self.detail_area = None;
            self.draw_memory_list(frame, area, &filtered);
        }
    }

    fn draw_memory_list(&mut self, frame: &mut ratatui::Frame, area: Rect, filtered: &[usize]) {
        self.list_area = area;
        let block = theme::drawer_block(&format!("Memories ({})", filtered.len()));
        let avail = usize::from(block.inner(area).width);
        let cat_nat = filtered
            .iter()
            .map(|&i| crate::display_width::display_width(&self.memories[i].category))
            .max()
            .unwrap_or(0)
            .max(1);
        let key_nat = filtered
            .iter()
            .map(|&i| crate::display_width::display_width(&self.memories[i].key))
            .max()
            .unwrap_or(0)
            .max(1);
        let content_nat = filtered
            .iter()
            .map(|&i| {
                let first = self.memories[i]
                    .content
                    .lines()
                    .next()
                    .unwrap_or(&self.memories[i].content);
                crate::display_width::display_width(first)
            })
            .max()
            .unwrap_or(0)
            .max(1);
        let (key_w, cat_w, content_w) =
            budget_three_columns(avail, 2, key_nat, cat_nat, content_nat);

        let items: Vec<ListItem> = filtered
            .iter()
            .map(|&i| {
                let m = &self.memories[i];
                let preview = m.content.lines().next().unwrap_or(&m.content);
                ListItem::new(Line::from(vec![
                    Span::styled(fit_column(&m.category, cat_w), theme::accent_style()),
                    Span::raw("  "),
                    Span::styled(fit_column(&m.key, key_w), theme::body_style()),
                    Span::raw("  "),
                    Span::styled(
                        crate::widgets::truncate_to_width(preview, content_w),
                        theme::dim_style(),
                    ),
                ]))
            })
            .collect();

        let list = List::new(items)
            .block(block)
            .highlight_style(theme::selected_bg_style());

        crate::widgets::render_panel_list(frame, list, area, &mut self.memory_state);
    }

    fn draw_memory_detail(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let block = theme::panel_block("Memory Detail");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let m: &MemoryEntryResult = match (&self.memory_detail, self.selected_memory_index()) {
            (Some(detail), _) => detail,
            (None, Some(idx)) => &self.memories[idx],
            (None, None) => {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        crate::i18n::t("zc-dashboard-no-entry"),
                        theme::dim_style(),
                    )),
                    inner,
                );
                return;
            }
        };
        let mut lines = vec![
            detail_line(&crate::i18n::t("zc-dashboard-detail-key"), &m.key),
            detail_line(&crate::i18n::t("zc-dashboard-detail-category"), &m.category),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-namespace"),
                &m.namespace,
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-timestamp"),
                &m.timestamp,
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-agent"),
                m.agent_alias.as_deref().unwrap_or("\u{2014}"),
            ),
        ];
        if let Some(score) = m.score {
            lines.push(detail_line(
                &crate::i18n::t("zc-dashboard-detail-score"),
                &format!("{score:.3}"),
            ));
        }
        if let Some(imp) = m.importance {
            lines.push(detail_line(
                &crate::i18n::t("zc-dashboard-detail-importance"),
                &format!("{imp:.2}"),
            ));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            crate::i18n::t("zc-dashboard-section-content"),
            theme::heading_style(),
        )));
        for l in m.content.lines() {
            lines.push(Line::from(Span::styled(l.to_string(), theme::body_style())));
        }

        crate::widgets::render_scrolled_lines(frame, inner, lines, &mut self.detail_scroll);
    }

    fn filtered_memory_indices(&self) -> Vec<usize> {
        self.memories
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                if self.search_query.is_empty() {
                    return true;
                }
                let q = self.search_query.to_lowercase();
                m.key.to_lowercase().contains(&q)
                    || m.content.to_lowercase().contains(&q)
                    || m.category.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn selected_memory_index(&self) -> Option<usize> {
        let filtered = self.filtered_memory_indices();
        let sel = self.memory_state.selected()?;
        filtered.get(sel).copied()
    }

    // ── Health tab ───────────────────────────────────────────────

    fn draw_health(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        health: Option<&serde_json::Value>,
    ) {
        let block = theme::panel_block("Health");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let Some(h) = health else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-loading"),
                    theme::dim_style(),
                )),
                inner,
            );
            return;
        };

        let mut lines = Vec::new();
        if let Some(obj) = h.as_object() {
            lines.extend(health_status_lines(obj));

            // Process stats
            if let Some(process) = obj.get("process") {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    crate::i18n::t("zc-dashboard-section-process"),
                    theme::heading_style(),
                )));
                if let Some(rss) = process.get("rss_bytes").and_then(|v| v.as_u64())
                    && rss > 0
                {
                    let total = process
                        .get("system_ram_total_bytes")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let rss_str = format_bytes(rss);
                    let val = if total > 0 {
                        let pct = (rss as f64 / total as f64) * 100.0;
                        format!("{rss_str} / {} ({pct:.1}%)", format_bytes(total))
                    } else {
                        rss_str
                    };
                    lines.push(Line::from(vec![
                        Span::styled("  RAM      ", theme::dim_style()),
                        Span::styled(val, theme::body_style()),
                    ]));
                }
                if let Some(cpu) = process.get("cpu_percent").and_then(|v| v.as_f64()) {
                    let ncpu = process
                        .get("num_cpus")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let val = if ncpu > 0 {
                        crate::i18n::t_args(
                            "zc-dashboard-cpu-with-cores",
                            &[("cpu", &format!("{cpu:.1}%")), ("cores", &ncpu.to_string())],
                        )
                    } else {
                        format!("{cpu:.1}%")
                    };
                    lines.push(Line::from(vec![
                        Span::styled("  CPU      ", theme::dim_style()),
                        Span::styled(val, theme::body_style()),
                    ]));
                }
            }

            // Components
            if let Some(components) = obj.get("components").and_then(|v| v.as_object()) {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    crate::i18n::t("zc-dashboard-section-components"),
                    theme::heading_style(),
                )));
                let comp_w = components
                    .keys()
                    .map(|name| crate::display_width::display_width(name))
                    .max()
                    .unwrap_or(0)
                    .saturating_add(2)
                    .max(24);
                for (name, val) in components {
                    let status = val
                        .as_object()
                        .and_then(|o| o.get("status"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let style = match status {
                        "healthy" | "ok" => theme::success_style(),
                        "degraded" => theme::warn_style(),
                        _ => theme::status_error_style(),
                    };
                    let dot = match status {
                        "healthy" | "ok" => "\u{25cf}",
                        _ => "\u{25cb}",
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {dot} "), style),
                        Span::styled(padded_status_label(name, comp_w), theme::body_style()),
                        Span::styled(status, style),
                    ]));
                }
            }

            // Raw JSON fallback for any other fields
            let known = [
                "status",
                "uptime_seconds",
                "components",
                "pid",
                "updated_at",
                "process",
            ];
            let extras: Vec<_> = obj
                .keys()
                .filter(|k| !known.contains(&k.as_str()))
                .collect();
            if !extras.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    crate::i18n::t("zc-dashboard-section-details"),
                    theme::heading_style(),
                )));
                for key in extras {
                    if let Some(val) = obj.get(key) {
                        let val_str = if let Some(s) = val.as_str() {
                            s.to_string()
                        } else {
                            serde_json::to_string_pretty(val).unwrap_or_default()
                        };
                        for (i, line) in val_str.lines().enumerate() {
                            if i == 0 {
                                lines.push(Line::from(vec![
                                    Span::styled(format!("  {key:<22}"), theme::dim_style()),
                                    Span::styled(line.to_string(), theme::body_style()),
                                ]));
                            } else {
                                lines.push(Line::from(Span::styled(
                                    format!("  {:<22}{line}", ""),
                                    theme::body_style(),
                                )));
                            }
                        }
                    }
                }
            }
        } else {
            // Non-object health response — dump as JSON
            let pretty = serde_json::to_string_pretty(h).unwrap_or_default();
            for line in pretty.lines() {
                lines.push(Line::from(Span::styled(
                    line.to_string(),
                    theme::body_style(),
                )));
            }
        }

        crate::widgets::render_scrolled_lines(frame, inner, lines, &mut self.health_scroll);
    }

    // ── Cost tab ─────────────────────────────────────────────────

    fn draw_cost(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let block = theme::panel_block("Cost");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if let Some(ref err) = self.cost_error {
            frame.render_widget(
                Paragraph::new(Span::styled(err.as_str(), theme::warn_style()))
                    .wrap(Wrap { trim: true }),
                inner,
            );
            return;
        }

        let Some(ref c) = self.cost else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-loading"),
                    theme::dim_style(),
                )),
                inner,
            );
            return;
        };

        let mut lines = vec![
            Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-summary"),
                theme::heading_style(),
            )),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-session"),
                &format!("${:.6}", c.session_cost_usd),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-daily"),
                &format!("${:.6}", c.daily_cost_usd),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-monthly"),
                &format!("${:.6}", c.monthly_cost_usd),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-tokens"),
                &format_tokens(c.total_tokens),
            ),
            detail_line(
                &crate::i18n::t("zc-dashboard-detail-requests"),
                &c.request_count.to_string(),
            ),
        ];

        // By-period breakdown (day / month / quarter / YTD) for the user's
        // account — mirrors a typical CLI report. Paid vs free tokens make the
        // split explicit (free models contribute $0).
        if !self.cost_periods.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-by-period"),
                theme::heading_style(),
            )));
            lines.push(Line::from(Span::styled(
                format!(
                    "  {:<10} {:>12} {:>12} {:>12} {:>7}",
                    crate::i18n::t("zc-dashboard-col-period"),
                    crate::i18n::t("zc-dashboard-col-cost"),
                    crate::i18n::t("zc-dashboard-col-paid-tok"),
                    crate::i18n::t("zc-dashboard-col-free-tok"),
                    crate::i18n::t("zc-dashboard-col-reqs")
                ),
                theme::dim_style(),
            )));
            for (label, summary) in &self.cost_periods {
                let (paid_tok, free_tok) =
                    summary.by_model.values().fold((0u64, 0u64), |(p, f), m| {
                        if m.cost_usd > 0.0 {
                            (p.saturating_add(m.total_tokens), f)
                        } else {
                            (p, f.saturating_add(m.total_tokens))
                        }
                    });
                let cost_style = if summary.session_cost_usd > 0.0 {
                    theme::accent_style()
                } else {
                    theme::success_style()
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {label:<10}"), theme::body_style()),
                    Span::styled(format!("{:>12.4}", summary.session_cost_usd), cost_style),
                    Span::styled(
                        format!(" {:>11}", format_tokens(paid_tok)),
                        theme::accent_style(),
                    ),
                    Span::styled(
                        format!(" {:>11}", format_tokens(free_tok)),
                        theme::success_style(),
                    ),
                    Span::styled(format!("{:>7}", summary.request_count), theme::dim_style()),
                ]));
            }
        }

        // Organization-level billed snapshot. Appends the org billing
        // section: a present snapshot renders the billed rows, a broken
        // snapshot (cost/org RPC error) renders a warning, and an absent
        // snapshot renders nothing. See `org_section_lines`.
        lines.extend(org_section_lines(
            self.cost_org.as_ref(),
            self.cost_org_error.as_deref(),
            frac_year_elapsed(),
        ));

        if !c.by_model.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-by-model"),
                theme::heading_style(),
            )));
            let mut models: Vec<_> = c.by_model.values().collect();
            models.sort_by(|a, b| {
                b.cost_usd
                    .partial_cmp(&a.cost_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let model_w = models
                .iter()
                .map(|m| crate::display_width::display_width(&m.model))
                .max()
                .unwrap_or(0)
                .saturating_add(2)
                .max(36);
            for m in models {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {}", padded_status_label(&m.model, model_w)),
                        theme::body_style(),
                    ),
                    Span::styled(format!("${:.6}", m.cost_usd), theme::accent_style()),
                    Span::styled(
                        format!(
                            "  {} reqs  {} tok",
                            m.request_count,
                            format_tokens(m.total_tokens)
                        ),
                        theme::dim_style(),
                    ),
                ]));
            }
        }

        if !c.by_agent.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-by-agent"),
                theme::heading_style(),
            )));
            let mut agents: Vec<_> = c.by_agent.values().collect();
            agents.sort_by(|a, b| {
                b.cost_usd
                    .partial_cmp(&a.cost_usd)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let agent_w = agents
                .iter()
                .map(|a| crate::display_width::display_width(&a.agent_alias))
                .max()
                .unwrap_or(0)
                .saturating_add(2)
                .max(20);
            for a in agents {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {}", padded_status_label(&a.agent_alias, agent_w)),
                        theme::body_style(),
                    ),
                    Span::styled(format!("${:.6}", a.cost_usd), theme::accent_style()),
                    Span::styled(
                        format!(
                            "  {} reqs  {} tok",
                            a.request_count,
                            format_tokens(a.total_tokens)
                        ),
                        theme::dim_style(),
                    ),
                ]));
            }
        }

        crate::widgets::render_scrolled_lines(frame, inner, lines, &mut self.cost_scroll);
    }

    // ── Cron tab ─────────────────────────────────────────────────

    fn draw_cron(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let filtered = self.filtered_cron_indices();

        if self.detail_open {
            let list_pct = 100u16.saturating_sub(self.detail_pct);
            let hsplit = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(list_pct),
                    Constraint::Percentage(self.detail_pct),
                ])
                .split(area);
            self.draw_cron_list(frame, hsplit[0], &filtered);
            self.draw_cron_detail(frame, hsplit[1]);
            self.detail_area = Some(hsplit[1]);
        } else {
            self.detail_area = None;
            self.draw_cron_list(frame, area, &filtered);
        }
    }

    fn draw_cron_list(&mut self, frame: &mut ratatui::Frame, area: Rect, filtered: &[usize]) {
        self.list_area = area;
        let block = theme::drawer_block(&format!("Cron Jobs ({})", filtered.len()));
        let avail = usize::from(block.inner(area).width).saturating_sub(2);
        let gap = 2usize;

        struct CronRow<'a> {
            enabled: bool,
            label: &'a str,
            agent: &'a str,
            sched: String,
            status: Option<&'a str>,
            next: Option<String>,
            preview: Option<&'a str>,
        }

        let rows: Vec<CronRow<'_>> = filtered
            .iter()
            .map(|&i| {
                let j = &self.cron_jobs[i];
                let label = j.name.as_deref().unwrap_or(&j.id);
                let sched = match &j.schedule {
                    CronSchedule::Cron { expr, .. } => expr.clone(),
                    CronSchedule::At { at } => format!("at {at}"),
                    CronSchedule::Every { every_ms } => format!("every {}s", every_ms / 1000),
                };
                let status = j
                    .last_status
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let next = (!j.next_run.trim().is_empty()).then(|| format!("next {}", j.next_run));
                let preview = if !j.command.trim().is_empty() {
                    j.command.lines().next().map(str::trim)
                } else {
                    j.prompt
                        .as_deref()
                        .and_then(|p| p.lines().next())
                        .map(str::trim)
                }
                .filter(|s| !s.is_empty());
                CronRow {
                    enabled: j.enabled,
                    label,
                    agent: &j.agent_alias,
                    sched,
                    status,
                    next,
                    preview,
                }
            })
            .collect();

        let label_nat = rows
            .iter()
            .map(|r| crate::display_width::display_width(r.label))
            .max()
            .unwrap_or(0)
            .max(1);
        let agent_nat = rows
            .iter()
            .map(|r| crate::display_width::display_width(r.agent))
            .max()
            .unwrap_or(0)
            .max(1);
        let sched_nat = rows
            .iter()
            .map(|r| crate::display_width::display_width(&r.sched))
            .max()
            .unwrap_or(0)
            .max(1);
        let status_nat = rows
            .iter()
            .filter_map(|r| r.status)
            .map(crate::display_width::display_width)
            .max()
            .unwrap_or(0);
        let next_nat = rows
            .iter()
            .filter_map(|r| r.next.as_deref())
            .map(crate::display_width::display_width)
            .max()
            .unwrap_or(0);
        let has_preview = rows.iter().any(|r| r.preview.is_some());

        let label_cap = if avail >= 80 && (status_nat > 0 || next_nat > 0) {
            (avail * 45 / 100).max(28)
        } else {
            avail
        };
        let (label_w, agent_w, sched_w) =
            budget_three_columns(avail, gap, label_nat.min(label_cap), agent_nat, sched_nat);
        let mut used = label_w + gap + agent_w + gap + sched_w;

        let status_w = if status_nat > 0 && avail.saturating_sub(used) >= gap + status_nat {
            used += gap + status_nat;
            status_nat
        } else {
            0
        };
        let next_w = if next_nat > 0 && avail.saturating_sub(used) >= gap + 12.min(next_nat) {
            let w = next_nat.min(avail.saturating_sub(used + gap));
            used += gap + w;
            w
        } else {
            0
        };
        let preview_w = if has_preview && avail.saturating_sub(used) >= gap + 16 {
            avail.saturating_sub(used + gap)
        } else {
            0
        };

        let items: Vec<ListItem> = rows
            .iter()
            .map(|r| {
                let status_style = if r.enabled {
                    theme::success_style()
                } else {
                    theme::dim_style()
                };
                let dot = if r.enabled { "\u{25cf}" } else { "\u{25cb}" };
                let has_tail = status_w > 0 || next_w > 0 || preview_w > 0;
                let mut spans = vec![
                    Span::styled(format!("{dot} "), status_style),
                    Span::styled(fit_column(r.label, label_w), theme::body_style()),
                    Span::raw("  "),
                    Span::styled(fit_column(r.agent, agent_w), theme::accent_style()),
                    Span::raw("  "),
                    Span::styled(
                        if has_tail {
                            fit_column(&r.sched, sched_w)
                        } else {
                            crate::widgets::truncate_to_width(&r.sched, sched_w)
                        },
                        theme::dim_style(),
                    ),
                ];
                if status_w > 0 {
                    let has_after_status = next_w > 0 || preview_w > 0;
                    let (text, style) = match r.status {
                        Some(st) => (st, cron_run_status_style(st)),
                        None => ("\u{2014}", theme::dim_style()),
                    };
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        if has_after_status {
                            fit_column(text, status_w)
                        } else {
                            crate::widgets::truncate_to_width(text, status_w)
                        },
                        style,
                    ));
                }
                if next_w > 0 {
                    let text = r.next.as_deref().unwrap_or("\u{2014}");
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        if preview_w > 0 {
                            fit_column(text, next_w)
                        } else {
                            crate::widgets::truncate_to_width(text, next_w)
                        },
                        theme::dim_style(),
                    ));
                }
                if preview_w > 0
                    && let Some(preview) = r.preview
                {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        crate::widgets::truncate_to_width(preview, preview_w),
                        theme::dim_style(),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let list = List::new(items)
            .block(block)
            .highlight_style(theme::selected_bg_style());

        crate::widgets::render_panel_list(frame, list, area, &mut self.cron_state);
    }

    fn draw_cron_detail(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let block = theme::panel_block("Cron Detail");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let Some(idx) = self.selected_cron_index() else {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    crate::i18n::t("zc-dashboard-no-job"),
                    theme::dim_style(),
                )),
                inner,
            );
            return;
        };

        let j = &self.cron_jobs[idx];
        let sched_str = match &j.schedule {
            CronSchedule::Cron { expr, tz } => {
                let tz_str = tz.as_deref().unwrap_or("UTC");
                format!("cron: {expr} ({tz_str})")
            }
            CronSchedule::At { at } => format!("at: {at}"),
            CronSchedule::Every { every_ms } => format!("every: {}s", every_ms / 1000),
        };

        let mut lines = aligned_detail_lines(&[
            ("ID".to_string(), j.id.clone()),
            (
                crate::i18n::t("zc-dashboard-detail-name"),
                j.name.as_deref().unwrap_or("\u{2014}").to_string(),
            ),
            (
                crate::i18n::t("zc-dashboard-detail-agent"),
                j.agent_alias.clone(),
            ),
            (
                crate::i18n::t("zc-dashboard-detail-enabled"),
                if j.enabled {
                    crate::i18n::t("zc-dashboard-yes")
                } else {
                    crate::i18n::t("zc-dashboard-no")
                },
            ),
            (crate::i18n::t("zc-dashboard-detail-schedule"), sched_str),
            (
                crate::i18n::t("zc-dashboard-detail-created"),
                j.created_at.clone(),
            ),
            (
                crate::i18n::t("zc-dashboard-detail-next-run"),
                j.next_run.clone(),
            ),
            (
                crate::i18n::t("zc-dashboard-detail-last-run"),
                j.last_run.as_deref().unwrap_or("\u{2014}").to_string(),
            ),
            (
                crate::i18n::t("zc-dashboard-detail-last-status"),
                j.last_status.as_deref().unwrap_or("\u{2014}").to_string(),
            ),
            (
                crate::i18n::t("zc-dashboard-actions"),
                self.cron_action_hint(),
            ),
        ]);

        if !j.command.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-command"),
                theme::heading_style(),
            )));
            for l in j.command.lines() {
                lines.push(Line::from(Span::styled(l.to_string(), theme::body_style())));
            }
        }
        if let Some(ref prompt) = j.prompt {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-prompt"),
                theme::heading_style(),
            )));
            for l in prompt.lines() {
                lines.push(Line::from(Span::styled(l.to_string(), theme::body_style())));
            }
        }
        if let Some(ref output) = j.last_output {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-last-output"),
                theme::heading_style(),
            )));
            for l in output.lines() {
                lines.push(Line::from(Span::styled(l.to_string(), theme::body_style())));
            }
        }

        if self.cron_trigger_job_id.as_deref() == Some(j.id.as_str())
            && let Some(message) = &self.cron_trigger_message
        {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-section-manual-run"),
                theme::heading_style(),
            )));
            for l in message.lines() {
                lines.push(Line::from(Span::styled(l.to_string(), theme::body_style())));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            crate::i18n::t("zc-dashboard-section-recent-runs"),
            theme::heading_style(),
        )));
        if self.cron_runs_job_id.as_deref() != Some(j.id.as_str()) {
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-loading-runs"),
                theme::dim_style(),
            )));
        } else if let Some(error) = &self.cron_runs_error {
            lines.push(Line::from(Span::styled(
                format!("{}: {error}", crate::i18n::t("zc-dashboard-runs-error")),
                theme::error_style(),
            )));
        } else if self.cron_runs.is_empty()
            && self.cron_trigger_inflight_job_id.as_deref() != Some(j.id.as_str())
        {
            lines.push(Line::from(Span::styled(
                crate::i18n::t("zc-dashboard-no-runs"),
                theme::dim_style(),
            )));
        } else {
            let pending_status = crate::i18n::t("zc-dashboard-run-pending-status");
            let status_w = self
                .cron_runs
                .iter()
                .map(|r| crate::display_width::display_width(&r.status))
                .chain(
                    (self.cron_trigger_inflight_job_id.as_deref() == Some(j.id.as_str()))
                        .then(|| crate::display_width::display_width(&pending_status)),
                )
                .max()
                .unwrap_or(0)
                .max(8);
            let output_max = usize::from(inner.width).saturating_sub(2).max(96);
            if self.cron_trigger_inflight_job_id.as_deref() == Some(j.id.as_str()) {
                lines.push(Line::from(vec![
                    Span::styled("#... ", theme::dim_style()),
                    Span::styled(format!("{}  ", truncate(&j.id, 24)), theme::dim_style()),
                    Span::styled(
                        padded_status_label(&pending_status, status_w),
                        theme::warn_style(),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        format!(
                            "{}  {}",
                            crate::i18n::t("zc-dashboard-run-pending-window"),
                            format_duration_ms(None)
                        ),
                        theme::dim_style(),
                    ),
                ]));
                lines.push(Line::from(Span::styled(
                    format!("  {}", crate::i18n::t("zc-dashboard-run-pending-output")),
                    theme::dim_style(),
                )));
            }
            for run in &self.cron_runs {
                let status_style = cron_run_status_style(&run.status);
                let run_window = if run.finished_at.trim().is_empty() {
                    run.started_at.clone()
                } else {
                    format!("{} -> {}", run.started_at, run.finished_at)
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("#{} ", run.id), theme::dim_style()),
                    Span::styled(
                        format!("{}  ", truncate(&run.job_id, 24)),
                        theme::dim_style(),
                    ),
                    Span::styled(padded_status_label(&run.status, status_w), status_style),
                    Span::raw("  "),
                    Span::styled(
                        format!("{}  {}", run_window, format_duration_ms(run.duration_ms)),
                        theme::dim_style(),
                    ),
                ]));
                if let Some(output) = run.output.as_deref().filter(|s| !s.trim().is_empty()) {
                    for l in output.lines().take(3) {
                        lines.push(Line::from(Span::styled(
                            format!("  {}", crate::widgets::truncate_to_width(l, output_max)),
                            theme::body_style(),
                        )));
                    }
                }
            }
        }

        crate::widgets::render_scrolled_lines(frame, inner, lines, &mut self.detail_scroll);
    }

    fn filtered_cron_indices(&self) -> Vec<usize> {
        self.cron_jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| {
                if self.search_query.is_empty() {
                    return true;
                }
                let q = self.search_query.to_lowercase();
                j.id.to_lowercase().contains(&q)
                    || j.name.as_deref().unwrap_or("").to_lowercase().contains(&q)
                    || j.agent_alias.to_lowercase().contains(&q)
                    || j.command.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn selected_cron_index(&self) -> Option<usize> {
        let filtered = self.filtered_cron_indices();
        let sel = self.cron_state.selected()?;
        filtered.get(sel).copied()
    }

    // ── Key handling ─────────────────────────────────────────────

    pub(crate) async fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.agent_rename.is_some() {
            return self.handle_agent_rename_key(key).await;
        }
        if self.search_active {
            return self.handle_search_key(key);
        }
        if self.detail_open {
            return self.handle_detail_key(key).await;
        }
        self.handle_normal_key(key).await
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> bool {
        use crate::keymap::SearchBoxAction;
        match SearchBoxAction::from_chord(&key) {
            Some(SearchBoxAction::Accept) => {
                self.search_query = self.search_buf.clone();
                self.search_active = false;
                // Force re-poll so server-side search (memories) picks up query.
                self.last_poll = None;
            }
            Some(SearchBoxAction::Cancel) => {
                // Restore the query from before search was activated.
                self.search_query = self.search_query_saved.clone();
                self.search_buf = self.search_query_saved.clone();
                self.search_active = false;
            }
            Some(SearchBoxAction::Backspace) => {
                self.search_buf.pop();
                // Live-filter for client-side tabs (agents, cron).
                // Server-side tabs (sessions, memories) wait for Enter.
                if !matches!(self.tab, Tab::Sessions | Tab::Memories) {
                    self.search_query = self.search_buf.clone();
                }
            }
            _ => {
                if let KeyCode::Char(c) = key.code
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    self.search_buf.push(c);
                    if !matches!(self.tab, Tab::Sessions | Tab::Memories) {
                        self.search_query = self.search_buf.clone();
                    }
                }
            }
        }
        false
    }

    async fn handle_detail_key(&mut self, key: KeyEvent) -> bool {
        use crate::keymap::DashboardTabAction;
        match DashboardTabAction::from_chord(&key) {
            Some(DashboardTabAction::CloseDetail) | Some(DashboardTabAction::OpenDetail) => {
                self.detail_open = false;
                self.detail_scroll = 0;
                self.memory_detail = None;
                self.memory_detail_key = None;
                self.session_messages.clear();
                self.session_messages_id = None;
                self.cron_runs.clear();
                self.cron_runs_job_id = None;
                self.cron_runs_error = None;
                self.cron_trigger_job_id = None;
                self.cron_trigger_message = None;
            }
            // Shift+J / Shift+K scroll the detail pane
            Some(DashboardTabAction::DetailScrollDown) => {
                self.detail_scroll = self.detail_scroll.saturating_add(1);
            }
            Some(DashboardTabAction::DetailScrollUp) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1);
            }
            Some(DashboardTabAction::DetailWidenDown) => {
                self.detail_scroll = self.detail_scroll.saturating_add(1);
            }
            Some(DashboardTabAction::DetailWidenUp) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1);
            }
            Some(DashboardTabAction::DetailWidenLeft) => {
                self.detail_pct = (self.detail_pct + 5).min(80);
            }
            Some(DashboardTabAction::DetailWidenRight) => {
                self.detail_pct = self.detail_pct.saturating_sub(5).max(20);
            }
            Some(DashboardTabAction::Down) => {
                self.move_list_down();
                self.detail_scroll = 0;
                self.on_selection_change().await;
            }
            Some(DashboardTabAction::Up) => {
                self.move_list_up();
                self.detail_scroll = 0;
                self.on_selection_change().await;
            }
            Some(DashboardTabAction::BeginSearch) => {
                self.search_query_saved = self.search_query.clone();
                self.search_active = true;
                self.search_buf = self.search_query.clone();
            }
            Some(DashboardTabAction::RenameAgent) if self.tab == Tab::Agents => {
                self.begin_agent_rename();
            }
            Some(DashboardTabAction::CopyDetail) => {
                self.search_query.clear();
                self.search_buf.clear();
                self.last_poll = None; // re-poll for server-side search
            }
            Some(DashboardTabAction::KillSession) if self.tab == Tab::Sessions => {
                self.kill_selected_session();
            }
            Some(DashboardTabAction::TriggerCron) if self.tab == Tab::Cron => {
                self.trigger_selected_cron();
            }
            _ => {}
        }
        false
    }

    async fn handle_normal_key(&mut self, key: KeyEvent) -> bool {
        use crate::keymap::{DashboardTabAction, GlobalAction};
        if GlobalAction::from_chord(&key) == Some(GlobalAction::Quit) {
            return true;
        }
        match DashboardTabAction::from_chord(&key) {
            Some(DashboardTabAction::NextTab) => self.next_tab(),
            Some(DashboardTabAction::PrevTab) => self.prev_tab(),
            Some(DashboardTabAction::Tab1) => self.set_tab(Tab::Overview),
            Some(DashboardTabAction::Tab2) => self.set_tab(Tab::Sessions),
            Some(DashboardTabAction::Tab3) => self.set_tab(Tab::Agents),
            Some(DashboardTabAction::Tab4) => self.set_tab(Tab::Memories),
            Some(DashboardTabAction::Tab5) => self.set_tab(Tab::Health),
            Some(DashboardTabAction::Tab6) => self.set_tab(Tab::Cost),
            Some(DashboardTabAction::Tab7) => self.set_tab(Tab::Cron),
            Some(DashboardTabAction::Down) => self.move_list_down(),
            Some(DashboardTabAction::Up) => self.move_list_up(),
            Some(DashboardTabAction::OpenDetail) if self.has_detail_pane() => {
                self.detail_open = true;
                self.detail_scroll = 0;
                self.detail_pct = 50;
                self.on_selection_change().await;
            }
            Some(DashboardTabAction::BeginSearch) => {
                self.search_query_saved = self.search_query.clone();
                self.search_active = true;
                self.search_buf = self.search_query.clone();
            }
            Some(DashboardTabAction::RenameAgent) if self.tab == Tab::Agents => {
                self.begin_agent_rename();
            }
            Some(DashboardTabAction::CopyDetail) => {
                self.search_query.clear();
                self.search_buf.clear();
                self.last_poll = None; // re-poll for server-side search
            }
            Some(DashboardTabAction::Refresh) => {
                self.poll_data().await;
            }
            Some(DashboardTabAction::TriggerCron) if self.tab == Tab::Cron => {
                self.trigger_selected_cron();
            }
            Some(DashboardTabAction::JumpEnd) => self.jump_to_end(),
            Some(DashboardTabAction::JumpStart) => self.jump_to_start(),
            _ => {}
        }

        // Health / Cost tabs scroll on j/k too — resolve again so the
        // outer dashboard match (which consumed the chord into Up/Down)
        // doesn't shadow the scroll behaviour.
        let action = DashboardTabAction::from_chord(&key);
        match self.tab {
            Tab::Health => match action {
                Some(DashboardTabAction::Down) => {
                    self.health_scroll = self.health_scroll.saturating_add(1);
                }
                Some(DashboardTabAction::Up) => {
                    self.health_scroll = self.health_scroll.saturating_sub(1);
                }
                _ => {}
            },
            Tab::Cost => match action {
                Some(DashboardTabAction::Down) => {
                    self.cost_scroll = self.cost_scroll.saturating_add(1);
                }
                Some(DashboardTabAction::Up) => {
                    self.cost_scroll = self.cost_scroll.saturating_sub(1);
                }
                _ => {}
            },
            Tab::Overview => match action {
                Some(DashboardTabAction::Down) => {
                    self.overview_scroll = self.overview_scroll.saturating_add(1);
                }
                Some(DashboardTabAction::Up) => {
                    self.overview_scroll = self.overview_scroll.saturating_sub(1);
                }
                _ => {}
            },
            _ => {}
        }

        false
    }

    fn begin_agent_rename(&mut self) {
        let Some(idx) = self.selected_agent_index() else {
            self.agent_rename_message = Some(DashboardMessage {
                text: crate::i18n::t("zc-dashboard-no-agent"),
                level: DashboardMessageLevel::Warn,
            });
            return;
        };
        let from = self.agents[idx].alias.clone();
        self.agent_rename = Some(AgentRenameState {
            from: from.clone(),
            buf: from,
        });
        self.agent_rename_message = None;
    }

    async fn handle_agent_rename_key(&mut self, key: KeyEvent) -> bool {
        use crate::keymap::ConfigEditorAction;
        let action = ConfigEditorAction::from_chord(&key);
        match action {
            Some(ConfigEditorAction::Cancel) => {
                self.agent_rename = None;
                self.agent_rename_message = None;
            }
            Some(ConfigEditorAction::Confirm) => {
                self.apply_agent_rename().await;
            }
            Some(ConfigEditorAction::Backspace) => {
                if let Some(rename) = self.agent_rename.as_mut() {
                    rename.buf.pop();
                }
            }
            _ => {
                if let KeyCode::Char(c) = key.code
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && let Some(rename) = self.agent_rename.as_mut()
                {
                    rename.buf.push(c);
                }
            }
        }
        false
    }

    async fn apply_agent_rename(&mut self) {
        let Some(rename) = &self.agent_rename else {
            return;
        };
        let from = rename.from.clone();
        let to = rename.buf.trim().to_string();
        if to.is_empty() {
            self.agent_rename_message = Some(DashboardMessage {
                text: crate::i18n::t("zc-dashboard-agent-rename-empty"),
                level: DashboardMessageLevel::Error,
            });
            return;
        }
        if from == to {
            self.agent_rename = None;
            self.agent_rename_message = Some(DashboardMessage {
                text: crate::i18n::t("zc-dashboard-agent-rename-unchanged"),
                level: DashboardMessageLevel::Info,
            });
            return;
        }

        match self.rpc.config_map_key_rename("agents", &from, &to).await {
            Ok(result) => {
                self.agent_rename = None;
                if let Ok(a) = self.rpc.agents_status().await {
                    self.agents = a.agents;
                    if !self.select_agent_alias(&to) {
                        self.search_query.clear();
                        self.search_buf.clear();
                        self.select_agent_alias(&to);
                    }
                }
                self.last_poll = None;
                if result.renamed {
                    if result.warnings.is_empty() {
                        self.agent_rename_message = Some(DashboardMessage {
                            text: crate::i18n::t_args(
                                "zc-dashboard-agent-rename-success",
                                &[("from", &from), ("to", &to)],
                            ),
                            level: DashboardMessageLevel::Info,
                        });
                    } else {
                        let warnings = result.warnings.join("; ");
                        self.agent_rename_message = Some(DashboardMessage {
                            text: crate::i18n::t_args(
                                "zc-dashboard-agent-rename-success-warnings",
                                &[("from", &from), ("to", &to), ("warnings", &warnings)],
                            ),
                            level: DashboardMessageLevel::Warn,
                        });
                    }
                } else {
                    self.agent_rename_message = Some(DashboardMessage {
                        text: crate::i18n::t("zc-dashboard-agent-rename-unchanged"),
                        level: DashboardMessageLevel::Info,
                    });
                }
            }
            Err(e) => {
                self.agent_rename_message = Some(DashboardMessage {
                    text: crate::i18n::t_args(
                        "zc-dashboard-agent-rename-failed",
                        &[("error", &e.to_string())],
                    ),
                    level: DashboardMessageLevel::Error,
                });
            }
        }
    }

    fn select_agent_alias(&mut self, alias: &str) -> bool {
        let Some(pos) = self
            .filtered_agent_indices()
            .iter()
            .position(|&idx| self.agents[idx].alias == alias)
        else {
            return false;
        };
        self.agent_state.select(Some(pos));
        self.detail_scroll = 0;
        true
    }

    /// Called when the list selection changes while the detail pane is open.
    async fn on_selection_change(&mut self) {
        if self.tab == Tab::Sessions && self.detail_open {
            self.load_session_messages().await;
        }
        if self.tab == Tab::Memories && self.detail_open {
            self.load_memory_detail().await;
        }
        if self.tab == Tab::Cron && self.detail_open {
            self.load_cron_runs().await;
        }
    }

    async fn load_cron_runs(&mut self) {
        let Some(idx) = self.selected_cron_index() else {
            self.cron_runs.clear();
            self.cron_runs_job_id = None;
            self.cron_runs_error = None;
            return;
        };
        let job_id = self.cron_jobs[idx].id.clone();
        self.cron_runs_job_id = Some(job_id.clone());
        match self.rpc.cron_runs(&job_id, Some(20)).await {
            Ok(res) => {
                if self.cron_runs_job_id.as_deref() == Some(job_id.as_str()) {
                    self.cron_runs = res.runs;
                    self.cron_runs_error = None;
                }
            }
            Err(e) => {
                if self.cron_runs_job_id.as_deref() == Some(job_id.as_str()) {
                    self.cron_runs.clear();
                    self.cron_runs_error = Some(e.to_string());
                }
            }
        }
    }

    fn trigger_selected_cron(&mut self) {
        let Some(idx) = self.selected_cron_index() else {
            self.cron_trigger_job_id = None;
            self.cron_trigger_message = Some(crate::i18n::t("zc-dashboard-no-job"));
            return;
        };
        let job_id = self.cron_jobs[idx].id.clone();
        if let Some(inflight_id) = self.cron_trigger_inflight_job_id.as_deref() {
            self.cron_trigger_message = Some(crate::i18n::t_args(
                "zc-dashboard-run-already-running",
                &[("id", inflight_id)],
            ));
            return;
        }

        self.cron_trigger_job_id = Some(job_id.clone());
        self.cron_trigger_message = Some(crate::i18n::t_args(
            "zc-dashboard-run-running",
            &[("id", &job_id)],
        ));
        self.cron_trigger_inflight_job_id = Some(job_id.clone());

        let rpc = Arc::clone(&self.rpc);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.cron_trigger_rx = Some(rx);
        tokio::spawn(async move {
            let result = rpc.cron_trigger(&job_id).await.map_err(|e| e.to_string());
            let jobs = rpc.cron_list().await.ok().map(|c| c.jobs);
            let runs = Some(
                rpc.cron_runs(&job_id, Some(20))
                    .await
                    .map(|r| r.runs)
                    .map_err(|e| e.to_string()),
            );
            let _ = tx.send(CronTriggerUpdate {
                job_id,
                result,
                jobs,
                runs,
            });
        });
        self.last_poll = None;
    }

    fn kill_selected_session(&mut self) {
        let Some(idx) = self.selected_session_index() else {
            self.session_kill_message = Some(DashboardMessage {
                text: crate::i18n::t("zc-dashboard-no-session"),
                level: DashboardMessageLevel::Warn,
            });
            self.session_kill_message_id = None;
            return;
        };
        let session_id = self.sessions[idx].session_id.clone();
        if let Some(inflight_id) = self.session_kill_inflight_id.as_deref() {
            self.session_kill_message = Some(DashboardMessage {
                text: crate::i18n::t_args(
                    "zc-dashboard-session-kill-already-running",
                    &[("id", inflight_id)],
                ),
                level: DashboardMessageLevel::Warn,
            });
            self.session_kill_message_id = Some(inflight_id.to_string());
            return;
        }

        self.session_kill_message = Some(DashboardMessage {
            text: crate::i18n::t_args("zc-dashboard-session-kill-running", &[("id", &session_id)]),
            level: DashboardMessageLevel::Info,
        });
        self.session_kill_message_id = Some(session_id.clone());
        self.session_kill_inflight_id = Some(session_id.clone());
        let rpc = Arc::clone(&self.rpc);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.session_kill_rx = Some(rx);
        tokio::spawn(async move {
            let result = rpc
                .session_kill(&session_id)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(SessionKillUpdate { session_id, result });
        });
    }

    fn drain_session_kill_updates(&mut self) {
        let Some(mut rx) = self.session_kill_rx.take() else {
            return;
        };
        while let Ok(update) = rx.try_recv() {
            let session_id = update.session_id;
            if self.session_kill_inflight_id.as_deref() == Some(session_id.as_str()) {
                self.session_kill_inflight_id = None;
            }
            match update.result {
                Ok(result) if result.killed => {
                    self.session_kill_message = Some(DashboardMessage {
                        text: crate::i18n::t_args(
                            "zc-dashboard-session-kill-succeeded",
                            &[("id", &result.session_id)],
                        ),
                        level: DashboardMessageLevel::Info,
                    });
                    self.session_kill_message_id = Some(session_id.clone());
                    // A refresh may remove the killed row before its reply is
                    // consumed. Close that empty detail, but not another tab's
                    // pane or a different session selected during the request.
                    if self.tab == Tab::Sessions
                        && self.detail_open
                        && self
                            .selected_session_index()
                            .and_then(|idx| self.sessions.get(idx))
                            .is_none_or(|session| session.session_id == result.session_id)
                    {
                        self.detail_open = false;
                        self.detail_scroll = 0;
                        self.session_messages.clear();
                        self.session_messages_id = None;
                        self.session_messages_total = 0;
                        self.session_messages_start = 0;
                    }
                }
                Ok(result) => {
                    self.session_kill_message = Some(DashboardMessage {
                        text: crate::i18n::t_args(
                            "zc-dashboard-session-kill-not-live",
                            &[("id", &result.session_id)],
                        ),
                        level: DashboardMessageLevel::Warn,
                    });
                    self.session_kill_message_id = Some(session_id.clone());
                }
                Err(error) => {
                    self.session_kill_message = Some(DashboardMessage {
                        text: crate::i18n::t_args(
                            "zc-dashboard-session-kill-failed",
                            &[("error", &error)],
                        ),
                        level: DashboardMessageLevel::Error,
                    });
                    self.session_kill_message_id = Some(session_id.clone());
                }
            }
            self.last_poll = None;
        }
        if self.session_kill_inflight_id.is_some() {
            self.session_kill_rx = Some(rx);
        }
    }

    fn drain_cron_trigger_updates(&mut self) {
        let Some(mut rx) = self.cron_trigger_rx.take() else {
            return;
        };
        while let Ok(update) = rx.try_recv() {
            if self.cron_trigger_inflight_job_id.as_deref() == Some(update.job_id.as_str()) {
                self.cron_trigger_inflight_job_id = None;
            }
            self.cron_trigger_job_id = Some(update.job_id.clone());
            match update.result {
                Ok(result) => {
                    let status = if result.success {
                        crate::i18n::t("zc-dashboard-run-succeeded")
                    } else {
                        crate::i18n::t("zc-dashboard-run-failed")
                    };
                    let output = result.output.trim();
                    self.cron_trigger_message = Some(if output.is_empty() {
                        format!("{status}: {}", result.id)
                    } else {
                        format!("{status}: {}\n{}", result.id, output)
                    });
                }
                Err(e) => {
                    self.cron_trigger_message = Some(format!(
                        "{}: {e}",
                        crate::i18n::t("zc-dashboard-run-failed")
                    ));
                }
            }
            if let Some(jobs) = update.jobs {
                self.cron_jobs = jobs;
            }
            let selected_matches = self
                .selected_cron_index()
                .and_then(|idx| self.cron_jobs.get(idx))
                .is_some_and(|job| job.id == update.job_id);
            if selected_matches || self.cron_runs_job_id.as_deref() == Some(update.job_id.as_str())
            {
                self.cron_runs_job_id = Some(update.job_id.clone());
                match update.runs {
                    Some(Ok(runs)) => {
                        self.cron_runs = runs;
                        self.cron_runs_error = None;
                    }
                    Some(Err(e)) => {
                        self.cron_runs_error = Some(e);
                    }
                    None => {}
                }
            }
            self.last_poll = None;
        }
        if self.cron_trigger_inflight_job_id.is_some() {
            self.cron_trigger_rx = Some(rx);
        }
    }

    /// Lazy-load the full memory entry for the currently-selected row
    /// via `memory/get`. Stores the result in `self.memory_detail` for
    /// the detail pane to render. Called when the Memory detail pane
    /// opens and after the selection changes while it's still open.
    async fn load_memory_detail(&mut self) {
        let Some(idx) = self.selected_memory_index() else {
            self.memory_detail = None;
            self.memory_detail_key = None;
            return;
        };
        let key = self.memories[idx].key.clone();
        self.memory_detail_key = Some(key.clone());
        match self.rpc.memory_get(&key).await {
            Ok(res) => {
                // Drop stale responses if the user moved the
                // selection while the daemon was answering.
                if self.memory_detail_key.as_deref() == Some(key.as_str()) {
                    self.memory_detail = res.entry;
                }
            }
            Err(_) => {
                if self.memory_detail_key.as_deref() == Some(key.as_str()) {
                    self.memory_detail = None;
                }
            }
        }
    }

    // ── Mouse handling ───────────────────────────────────────────

    pub(crate) fn handle_mouse(&mut self, evt: MouseEvent, _content_area: Rect) {
        use crossterm::event::MouseButton;

        let col = evt.column;
        let row = evt.row;

        match evt.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.tab == Tab::Agents
                    && self.agent_rename.is_none()
                    && let Some(area) = self.agent_alias_rename_area
                    && mouse::in_rect(col, row, area)
                {
                    self.begin_agent_rename();
                    return;
                }

                if self.tab == Tab::Overview
                    && let Some(idx) = mouse::panel_list_click_index(
                        col,
                        row,
                        self.overview_agents_area,
                        0,
                        self.agents.len(),
                    )
                    && let Some(agent) = self.agents.get(idx)
                {
                    let alias = agent.alias.clone();
                    self.focus_agent(&alias);
                    return;
                }

                // Tab bar clicks
                let labels: Vec<String> = TABS
                    .iter()
                    .map(|t| crate::i18n::t(t.fluent_key()))
                    .collect();
                let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                if let Some(idx) = mouse::tab_click_index(
                    col,
                    row,
                    self.tab_area,
                    &label_refs,
                    theme::TAB_GAP.len(),
                ) {
                    self.set_tab(TABS[idx]);
                    return;
                }

                // List clicks
                if mouse::in_rect(col, row, self.list_area) && self.has_detail_pane() {
                    let count = self.active_list_count();
                    let list_area = self.list_area;
                    let state = self.active_list_state_mut();
                    if let Some(idx) =
                        mouse::panel_list_click_index(col, row, list_area, state.offset(), count)
                    {
                        state.select(Some(idx));
                        if self.detail_open {
                            self.detail_scroll = 0;
                        }
                        if self.double_click.click(col, row) {
                            self.detail_open = true;
                            self.detail_scroll = 0;
                            self.detail_pct = 50;
                        }
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(evt.kind, MouseEventKind::ScrollUp);
                if self.tab == Tab::Overview && mouse::in_rect(col, row, self.overview_status_area)
                {
                    self.overview_scroll = if up {
                        self.overview_scroll.saturating_sub(3)
                    } else {
                        self.overview_scroll.saturating_add(3)
                    };
                } else if mouse::in_rect(col, row, self.list_area) {
                    let count = self.active_list_count();
                    let state = self.active_list_state_mut();
                    let i = state.selected().unwrap_or(0);
                    let new_i = mouse::list_scroll(i, count, up, 3);
                    state.select(Some(new_i));
                } else if let Some(detail) = self.detail_area
                    && mouse::in_rect(col, row, detail)
                {
                    if up {
                        self.detail_scroll = self.detail_scroll.saturating_sub(3);
                    } else {
                        self.detail_scroll = self.detail_scroll.saturating_add(3);
                    }
                }
            }
            _ => {}
        }
    }

    // ── Navigation helpers ───────────────────────────────────────

    fn next_tab(&mut self) {
        let idx = TABS.iter().position(|t| *t == self.tab).unwrap_or(0);
        self.set_tab(TABS[(idx + 1) % TABS.len()]);
    }

    fn prev_tab(&mut self) {
        let idx = TABS.iter().position(|t| *t == self.tab).unwrap_or(0);
        self.set_tab(TABS[(idx + TABS.len() - 1) % TABS.len()]);
    }

    fn set_tab(&mut self, tab: Tab) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.on_tab_change();
    }

    fn on_tab_change(&mut self) {
        self.detail_open = false;
        self.detail_scroll = 0;
        self.health_scroll = 0;
        self.cost_scroll = 0;
        self.overview_scroll = 0;
        self.cron_runs.clear();
        self.cron_runs_job_id = None;
        self.cron_runs_error = None;
        self.cron_trigger_job_id = None;
        self.cron_trigger_message = None;
        self.agent_rename = None;
        self.agent_rename_message = None;
        self.agent_alias_rename_area = None;
        // Force immediate data fetch for new tab
        self.last_poll = None;
    }

    fn focus_agent(&mut self, alias: &str) {
        self.set_tab(Tab::Agents);
        self.search_query.clear();
        self.search_buf.clear();
        self.search_query_saved.clear();

        let filtered = self.filtered_agent_indices();
        if let Some(pos) = filtered
            .iter()
            .position(|&idx| self.agents[idx].alias == alias)
        {
            self.agent_state.select(Some(pos));
        }
        self.detail_open = true;
        self.detail_scroll = 0;
        self.detail_pct = 50;
    }

    fn has_detail_pane(&self) -> bool {
        matches!(
            self.tab,
            Tab::Sessions | Tab::Agents | Tab::Memories | Tab::Cron
        )
    }

    fn cron_action_hint(&self) -> String {
        use crate::keymap::{DashboardTabAction as D, action_key_labels};

        let run = action_key_labels(D::TriggerCron).join("/");
        let refresh = action_key_labels(D::Refresh).join("/");
        crate::i18n::t_args(
            "zc-dashboard-cron-action-hint",
            &[("run", &run), ("refresh", &refresh)],
        )
    }

    fn active_list_state_mut(&mut self) -> &mut ListState {
        match self.tab {
            Tab::Sessions => &mut self.session_state,
            Tab::Agents => &mut self.agent_state,
            Tab::Memories => &mut self.memory_state,
            Tab::Cron => &mut self.cron_state,
            _ => &mut self.session_state, // fallback
        }
    }

    fn active_list_count(&self) -> usize {
        match self.tab {
            Tab::Sessions => self.filtered_session_indices().len(),
            Tab::Agents => self.filtered_agent_indices().len(),
            Tab::Memories => self.filtered_memory_indices().len(),
            Tab::Cron => self.filtered_cron_indices().len(),
            _ => 0,
        }
    }

    fn move_list_down(&mut self) {
        let count = self.active_list_count();
        if count == 0 {
            return;
        }
        let state = self.active_list_state_mut();
        match state.selected() {
            None => state.select(Some(0)),
            Some(i) if i + 1 < count => state.select(Some(i + 1)),
            _ => {}
        }
    }

    fn move_list_up(&mut self) {
        let count = self.active_list_count();
        if count == 0 {
            return;
        }
        let state = self.active_list_state_mut();
        match state.selected() {
            None => state.select(Some(0)),
            Some(i) if i > 0 => state.select(Some(i - 1)),
            _ => {}
        }
    }

    fn jump_to_end(&mut self) {
        let count = self.active_list_count();
        if count > 0 {
            self.active_list_state_mut().select(Some(count - 1));
        }
    }

    fn jump_to_start(&mut self) {
        let count = self.active_list_count();
        if count > 0 {
            self.active_list_state_mut().select(Some(0));
        }
    }

    /// Whether the pane is in a text-input mode (search bar or rename prompt active).
    pub(crate) fn wants_text_input(&self) -> bool {
        self.search_active || self.agent_rename.is_some()
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        if let Some(rename) = self.agent_rename.as_mut() {
            rename.buf.push_str(text);
            return;
        }
        if !self.search_active {
            return;
        }
        self.search_buf.push_str(text);
        if !matches!(self.tab, Tab::Sessions | Tab::Memories) {
            self.search_query = self.search_buf.clone();
        }
    }
}

impl crate::widgets::HelpContext for Dashboard {
    fn help_context(&self) -> crate::widgets::HelpNode {
        use crate::help::entries_for;
        use crate::keymap::DashboardTabAction as D;
        use crate::widgets::{HelpEntry as E, HelpNode};

        if self.search_active {
            return HelpNode::entries(entries_for([
                crate::keymap::SearchBoxAction::Accept,
                crate::keymap::SearchBoxAction::Cancel,
            ]));
        }

        if self.agent_rename.is_some() {
            return HelpNode::entries(entries_for([
                crate::keymap::SearchBoxAction::Accept,
                crate::keymap::SearchBoxAction::Cancel,
            ]));
        }

        // Global tab-switching always available.
        let tab_nav = entries_for([D::NextTab, D::PrevTab, D::Tab1, D::Refresh]);

        if self.detail_open {
            let mut detail = vec![
                D::CloseDetail,
                D::Up,
                D::Down,
                D::DetailScrollUp,
                D::DetailScrollDown,
                D::DetailWidenLeft,
                D::DetailWidenRight,
                D::Refresh,
                D::BeginSearch,
            ];
            if self.tab == Tab::Sessions {
                detail.push(D::KillSession);
            } else if self.tab == Tab::Cron {
                detail.push(D::TriggerCron);
            } else if self.tab == Tab::Agents {
                detail.push(D::RenameAgent);
            }
            return HelpNode::entries(entries_for(detail));
        }

        // Per-tab bindings — only show what actually works on this tab.
        let mut entries = tab_nav;
        match self.tab {
            Tab::Overview | Tab::Health | Tab::Cost => {
                // Read-only display tabs — no list, no detail, no search;
                // Up/Down scroll the content.
                entries.push(E::spacer());
                entries.extend(entries_for(vec![D::Up, D::Down]));
            }
            Tab::Sessions | Tab::Agents | Tab::Memories | Tab::Cron => {
                entries.push(E::spacer());
                let mut tab_actions = vec![
                    D::Up,
                    D::Down,
                    D::JumpEnd,
                    D::JumpStart,
                    D::OpenDetail,
                    D::BeginSearch,
                ];
                if self.tab == Tab::Cron {
                    tab_actions.push(D::TriggerCron);
                }
                if self.tab == Tab::Agents {
                    tab_actions.push(D::RenameAgent);
                }
                entries.extend(entries_for(tab_actions));
            }
        }
        HelpNode::entries(entries)
    }
}

// ── Helpers ──────────────────────────────────────────────────────

fn detail_line(label: &str, value: &str) -> Line<'static> {
    let width = crate::display_width::display_width(label)
        .saturating_add(1)
        .max(12);
    Line::from(vec![
        Span::styled(padded_status_label(label, width), theme::dim_style()),
        Span::styled(value.to_string(), theme::body_style()),
    ])
}

fn aligned_detail_lines(rows: &[(String, String)]) -> Vec<Line<'static>> {
    let width = rows
        .iter()
        .map(|(label, _)| crate::display_width::display_width(label))
        .max()
        .unwrap_or(0)
        .saturating_add(2)
        .max(12);
    rows.iter()
        .map(|(label, value)| {
            Line::from(vec![
                Span::styled(padded_status_label(label, width), theme::dim_style()),
                Span::styled(value.clone(), theme::body_style()),
            ])
        })
        .collect()
}

/// Truncate to `width` display cells and right-pad with spaces to the exact
/// same column width so tabular rows stay vertically aligned without collisions.
fn fit_column(text: &str, width: usize) -> String {
    let truncated = crate::widgets::truncate_to_width(text, width);
    padded_status_label(&truncated, width)
}

/// Allocate display-cell widths across three tabular columns separated by `gap`
/// spaces. The first column is the main, identifying one (job name, session
/// name, agent alias, memory key): it always keeps its full natural width when
/// the budget allows, and shrinks only after the secondary columns have been
/// squeezed. When the budget is too tight to hold all three, the secondary
/// columns drop out first so the main column stays visible.
fn budget_three_columns(
    avail: usize,
    gap: usize,
    nat_main: usize,
    nat_b: usize,
    nat_c: usize,
) -> (usize, usize, usize) {
    let budget = avail.saturating_sub(gap.saturating_mul(2));
    if nat_main + nat_b + nat_c <= budget {
        return (nat_main, nat_b, nat_c);
    }
    // Keep the main column at its full natural width, truncated only to the
    // budget. The secondary columns split whatever is left and are allowed to
    // drop to zero, never starving the main column.
    let main = nat_main.min(budget);
    let mut remaining = budget - main;
    let b = nat_b.min(remaining);
    remaining = remaining.saturating_sub(b);
    let c = nat_c.min(remaining);
    (main, b, c)
}

fn cron_run_status_style(status: &str) -> Style {
    if status.eq_ignore_ascii_case("ok") || status.eq_ignore_ascii_case("success") {
        theme::success_style()
    } else if status.eq_ignore_ascii_case("error") || status.eq_ignore_ascii_case("failed") {
        theme::status_error_style()
    } else if status.eq_ignore_ascii_case("degraded") || status.eq_ignore_ascii_case("warning") {
        theme::warn_style()
    } else {
        theme::body_style()
    }
}

fn format_duration_ms(duration_ms: Option<i64>) -> String {
    let Some(ms) = duration_ms else {
        return "-".to_string();
    };
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{:.1}m", ms as f64 / 60_000.0)
    }
}

fn detail_action_line(label: &str, value: &str, action: &str) -> Line<'static> {
    let mut line = detail_line(label, value);
    line.push_span(Span::styled(format!("  [{action}]"), theme::dim_style()));
    line
}

fn truncate(s: &str, max: usize) -> String {
    let first_line = s.lines().next().unwrap_or(s);
    if first_line.chars().count() > max {
        let truncated: String = first_line.chars().take(max).collect();
        format!("{truncated}...")
    } else {
        first_line.to_string()
    }
}

/// The first eight characters of a session id, the label of an unnamed
/// session. Session ids can hold non-ASCII text (sender names, ids chosen by
/// a gateway client), so the cut is on a character boundary.
fn short_session_id(session_id: &str) -> &str {
    session_id
        .char_indices()
        .nth(8)
        .and_then(|(end, _)| session_id.get(..end))
        .unwrap_or(session_id)
}

fn format_relative_time(epoch_secs: i64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let delta = (now - epoch_secs).max(0) as u64;
    if delta < 60 {
        "just now".to_string()
    } else if delta < 3600 {
        let m = delta / 60;
        format!("{m}m ago")
    } else if delta < 86400 {
        let h = delta / 3600;
        format!("{h}h ago")
    } else {
        let d = delta / 86400;
        format!("{d}d ago")
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// `(label, from, to)` RFC3339 windows for day / month / quarter / YTD,
/// period-to-date, in UTC. UTC on purpose: the daemon's cost tracker buckets
/// the Summary's Daily / Monthly totals and enforces `daily_limit_usd` /
/// `monthly_limit_usd` on UTC days and months, so local-midnight windows here
/// would show a different "today" on the same screen.
fn cost_period_windows() -> Vec<(String, String, String)> {
    cost_period_windows_at(chrono::Utc::now())
}

fn cost_period_windows_at(now: chrono::DateTime<chrono::Utc>) -> Vec<(String, String, String)> {
    use chrono::{Datelike, TimeZone, Utc};
    let to = now.to_rfc3339();
    let start = |month: u32, day: u32| -> String {
        Utc.with_ymd_and_hms(now.year(), month, day, 0, 0, 0)
            .single()
            .unwrap_or(now)
            .to_rfc3339()
    };
    let quarter = (now.month() - 1) / 3; // 0..=3
    vec![
        (
            crate::i18n::t("zc-dashboard-period-today"),
            start(now.month(), now.day()),
            to.clone(),
        ),
        (
            crate::i18n::t("zc-dashboard-period-month"),
            start(now.month(), 1),
            to.clone(),
        ),
        (
            format!(
                "{}{}",
                crate::i18n::t("zc-dashboard-period-quarter-prefix"),
                quarter + 1
            ),
            start(quarter * 3 + 1, 1),
            to.clone(),
        ),
        (
            format!(
                "{} {}",
                crate::i18n::t("zc-dashboard-period-ytd"),
                now.year()
            ),
            start(1, 1),
            to,
        ),
    ]
}

fn org_section_lines(
    org: Option<&crate::client::OrgCost>,
    err: Option<&str>,
    frac: f64,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(err) = err {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            crate::i18n::t("zc-dashboard-section-org"),
            theme::heading_style(),
        )));
        lines.push(Line::from(Span::styled(
            format!("  {err}"),
            theme::warn_style(),
        )));
    } else if let Some(org) = org {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            crate::i18n::t("zc-dashboard-section-org"),
            theme::heading_style(),
        )));
        let org_label = org
            .org_label
            .clone()
            .unwrap_or_else(|| crate::i18n::t("zc-dashboard-org-name"));
        if let Some(ref scope) = org.org {
            lines.push(org_scope_line(&org_label, scope, frac));
        }
        if let Some(ref scope) = org.personal {
            lines.push(org_scope_line(
                &crate::i18n::t("zc-dashboard-org-personal"),
                scope,
                frac,
            ));
        }
        if !org.generated.is_empty() || org.year != 0 {
            let mut note = String::from("  ");
            if org.year != 0 {
                note.push_str(&format!(
                    "{}{} ",
                    crate::i18n::t("zc-dashboard-org-fy-prefix"),
                    org.year
                ));
            }
            if !org.generated.is_empty() {
                note.push_str(&format!(
                    "{} {}",
                    crate::i18n::t("zc-dashboard-org-asof"),
                    org.generated
                ));
            }
            lines.push(Line::from(Span::styled(note, theme::dim_style())));
        }
    }
    lines
}

fn org_scope_line(label: &str, scope: &crate::client::OrgScopeStat, frac: f64) -> Line<'static> {
    let runrate = if scope.monthly.len() >= 2 {
        Some(scope.monthly[scope.monthly.len() - 2].cost_usd * 12.0)
    } else {
        scope.monthly.last().map(|m| m.cost_usd * 12.0)
    };
    let proj = runrate.unwrap_or(if frac > 0.0 {
        scope.ytd_cost_usd / frac
    } else {
        0.0
    });
    Line::from(vec![
        Span::styled(format!("  {label:<14}"), theme::body_style()),
        Span::styled(
            format!(
                "{} ${:>14.2}",
                crate::i18n::t("zc-dashboard-period-ytd"),
                scope.ytd_cost_usd
            ),
            theme::accent_style(),
        ),
        Span::styled(
            format!(
                "  {:>10} {}",
                format_tokens(scope.ytd_tokens),
                crate::i18n::t("zc-dashboard-org-tok")
            ),
            theme::dim_style(),
        ),
        Span::styled(
            format!(
                "   {} ${proj:>14.2}",
                crate::i18n::t("zc-dashboard-org-projyr")
            ),
            theme::warn_style(),
        ),
    ])
}

/// Fraction of the current local year elapsed (leap-year aware). Used to scale
/// a billed YTD into a naive full-year projection, matching the CLI report.
fn frac_year_elapsed() -> f64 {
    use chrono::{Datelike, Local};
    let now = Local::now();
    let y = now.year();
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = if leap { 366.0 } else { 365.0 };
    now.ordinal() as f64 / days
}

fn format_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

const OVERVIEW_STATUS_LABEL_KEYS: &[&str] = &[
    "zc-dashboard-label-daemon",
    "zc-dashboard-label-socket",
    "zc-dashboard-label-endpoint",
    "zc-dashboard-label-server",
    "zc-dashboard-label-client",
    "zc-dashboard-label-protocol",
    "zc-dashboard-label-config",
    "zc-dashboard-label-workspace",
    "zc-dashboard-label-code-cwd",
    "zc-dashboard-label-chat-cwd",
    "zc-dashboard-label-context",
    "zc-dashboard-label-code-context",
    "zc-dashboard-label-chat-context",
    "zc-dashboard-label-sessions",
    "zc-dashboard-label-daemon-memory",
    "zc-dashboard-label-daemon-cpu",
    "zc-dashboard-label-health",
];

const HEALTH_STATUS_LABEL_KEYS: &[&str] = &["zc-dashboard-label-uptime", "zc-dashboard-label-pid"];

fn overview_status_label_width() -> usize {
    status_label_width(
        OVERVIEW_STATUS_LABEL_KEYS
            .iter()
            .map(|key| crate::i18n::t(key)),
    )
}

fn health_status_label_width() -> usize {
    status_label_width(
        HEALTH_STATUS_LABEL_KEYS
            .iter()
            .map(|key| crate::i18n::t(key)),
    )
}

fn health_status_lines(obj: &serde_json::Map<String, serde_json::Value>) -> Vec<Line<'static>> {
    let label_width = health_status_label_width();
    let mut lines = Vec::new();

    // Overall status
    if let Some(uptime) = obj.get("uptime_seconds").and_then(|v| v.as_u64()) {
        lines.push(Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-uptime", label_width),
                theme::dim_style(),
            ),
            Span::styled(format_uptime(uptime), theme::body_style()),
        ]));
    }
    if let Some(pid) = obj.get("pid").and_then(|v| v.as_u64()) {
        lines.push(Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-pid", label_width),
                theme::dim_style(),
            ),
            Span::styled(pid.to_string(), theme::body_style()),
        ]));
    }

    lines
}

fn status_label_width<I, S>(labels: I) -> usize
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    labels
        .into_iter()
        .map(|label| crate::display_width::display_width(label.as_ref()))
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(11)
}

fn padded_status_label(label: &str, width: usize) -> String {
    let padding = width.saturating_sub(crate::display_width::display_width(label));
    format!("{label}{}", " ".repeat(padding))
}

fn status_label(label_key: &str, width: usize) -> String {
    padded_status_label(&crate::i18n::t(label_key), width)
}

fn overview_status_lines(
    connect_label: &str,
    insecure_tls: bool,
    status: &StatusResult,
    health: Option<&serde_json::Value>,
    code_cwd: Option<&str>,
    chat_cwd: Option<&str>,
    code_context: Option<FocusedRuntimeContext<'_>>,
    chat_context: Option<FocusedRuntimeContext<'_>>,
    sessions: &[(TurnStatus, String)],
    agents: &[AgentStatusEntry],
) -> Vec<Line<'static>> {
    let label_width = overview_status_label_width();
    let mut lines = vec![Line::from(vec![
        Span::styled(
            status_label("zc-dashboard-label-daemon", label_width),
            theme::dim_style(),
        ),
        Span::styled(
            daemon_label(connect_label).to_string(),
            theme::accent_style(),
        ),
    ])];

    if is_local_connection(connect_label) {
        if let Some(socket) = status
            .local_ipc_endpoint
            .as_deref()
            .or_else(|| local_socket_label(connect_label))
        {
            lines.push(Line::from(vec![
                Span::styled(
                    status_label("zc-dashboard-label-socket", label_width),
                    theme::dim_style(),
                ),
                Span::styled(socket.to_string(), theme::body_style()),
            ]));
        }
    } else if is_remote_connection(connect_label) {
        lines.push(Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-endpoint", label_width),
                theme::dim_style(),
            ),
            Span::styled(remote_endpoint_label(connect_label), theme::body_style()),
        ]));
    }

    if insecure_tls {
        lines.push(Line::from(Span::styled(
            crate::i18n::t("zc-dashboard-label-insecure-tls"),
            theme::warn_style(),
        )));
    }

    lines.extend([
        Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-server", label_width),
                theme::dim_style(),
            ),
            Span::styled(format!("v{}", status.server_version), theme::body_style()),
        ]),
        Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-client", label_width),
                theme::dim_style(),
            ),
            Span::styled(
                format!("v{}", env!("CARGO_PKG_VERSION")),
                theme::body_style(),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-protocol", label_width),
                theme::dim_style(),
            ),
            Span::styled(format!("{}", status.protocol_version), theme::body_style()),
        ]),
    ]);

    if let Some(config_path) = status
        .config_file
        .as_deref()
        .or(status.config_dir.as_deref())
    {
        let mut spans = vec![
            Span::styled(
                status_label("zc-dashboard-label-config", label_width),
                theme::dim_style(),
            ),
            Span::styled(config_path.to_string(), theme::body_style()),
        ];
        if let Some(config_kind) = status.config_kind.as_ref() {
            spans.extend([
                Span::styled(" (", theme::body_style()),
                Span::styled(
                    config_kind_label(config_kind),
                    config_kind_style(config_kind),
                ),
                Span::styled(")", theme::body_style()),
            ]);
        }
        lines.push(Line::from(spans));
    }

    lines.extend(workspace_lines(code_cwd, chat_cwd, label_width));
    lines.extend(runtime_context_lines(
        code_context,
        chat_context,
        agents,
        label_width,
    ));
    lines.extend(session_state_lines(sessions, label_width));

    lines.extend(health_rollup_lines(health, label_width));

    if let Some(h) = health
        && let Some(process) = h.get("process")
    {
        if let Some(rss) = process.get("rss_bytes").and_then(|v| v.as_u64())
            && rss > 0
        {
            let total = process
                .get("system_ram_total_bytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let rss_str = format_bytes(rss);
            let val = if total > 0 {
                let pct = (rss as f64 / total as f64) * 100.0;
                format!("{rss_str} / {} ({pct:.1}%)", format_bytes(total))
            } else {
                rss_str
            };
            lines.push(Line::from(vec![
                Span::styled(
                    status_label("zc-dashboard-label-daemon-memory", label_width),
                    theme::dim_style(),
                ),
                Span::styled(val, theme::body_style()),
            ]));
        }
        if let Some(cpu) = process.get("cpu_percent").and_then(|v| v.as_f64()) {
            let ncpu = process
                .get("num_cpus")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let val = if ncpu > 0 {
                crate::i18n::t_args(
                    "zc-dashboard-cpu-with-cores",
                    &[("cpu", &format!("{cpu:.1}%")), ("cores", &ncpu.to_string())],
                )
            } else {
                format!("{cpu:.1}%")
            };
            lines.push(Line::from(vec![
                Span::styled(
                    status_label("zc-dashboard-label-daemon-cpu", label_width),
                    theme::dim_style(),
                ),
                Span::styled(val, theme::body_style()),
            ]));
        } else {
            let ncpu = process
                .get("num_cpus")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let val = if ncpu > 0 {
                crate::i18n::t_args(
                    "zc-dashboard-cpu-with-cores",
                    &[
                        ("cpu", &crate::i18n::t("zc-dashboard-loading")),
                        ("cores", &ncpu.to_string()),
                    ],
                )
            } else {
                crate::i18n::t("zc-dashboard-loading")
            };
            lines.push(Line::from(vec![
                Span::styled(
                    status_label("zc-dashboard-label-daemon-cpu", label_width),
                    theme::dim_style(),
                ),
                Span::styled(val, theme::dim_style()),
            ]));
        }
    } else {
        lines.push(Line::from(vec![
            Span::styled(
                status_label("zc-dashboard-label-daemon-cpu", label_width),
                theme::dim_style(),
            ),
            Span::styled(crate::i18n::t("zc-dashboard-loading"), theme::dim_style()),
        ]));
    }

    lines
}

fn config_kind_label(kind: &str) -> String {
    match kind {
        "default" => crate::i18n::t("zc-dashboard-config-kind-default"),
        "custom" => crate::i18n::t("zc-dashboard-config-kind-custom"),
        "temporary" => crate::i18n::t("zc-dashboard-config-kind-temporary"),
        other => other.to_string(),
    }
}

fn config_kind_style(kind: &str) -> Style {
    match kind {
        "default" => theme::body_style(),
        "custom" => theme::accent_style(),
        "temporary" => theme::warn_style(),
        _ => theme::body_style(),
    }
}

fn daemon_label(connect_label: &str) -> String {
    if is_local_connection(connect_label) {
        crate::i18n::t("zc-dashboard-daemon-local")
    } else if is_remote_connection(connect_label) {
        crate::i18n::t("zc-dashboard-daemon-remote")
    } else {
        connect_label.to_string()
    }
}

fn is_local_connection(connect_label: &str) -> bool {
    connect_label.starts_with("local:")
}

fn is_remote_connection(connect_label: &str) -> bool {
    connect_label.starts_with("ws://") || connect_label.starts_with("wss://")
}

fn local_socket_label(connect_label: &str) -> Option<&str> {
    connect_label.strip_prefix("local:")
}

fn remote_endpoint_label(connect_label: &str) -> String {
    let Ok(url) = url::Url::parse(connect_label) else {
        return connect_label.to_string();
    };
    if !matches!(url.scheme(), "ws" | "wss") {
        return connect_label.to_string();
    }

    let mut safe = String::from(url.scheme());
    safe.push_str("://");
    if let Some(host) = url.host() {
        safe.push_str(&host.to_string());
    }
    if let Some(port) = url.port() {
        safe.push(':');
        safe.push_str(&port.to_string());
    }
    safe
}

fn workspace_lines(
    code_cwd: Option<&str>,
    chat_cwd: Option<&str>,
    label_width: usize,
) -> Vec<Line<'static>> {
    match (code_cwd, chat_cwd) {
        (Some(code), Some(chat)) if code != chat => vec![
            status_row(
                "zc-dashboard-label-code-cwd",
                code,
                theme::body_style(),
                label_width,
            ),
            status_row(
                "zc-dashboard-label-chat-cwd",
                chat,
                theme::body_style(),
                label_width,
            ),
        ],
        (Some(cwd), _) | (_, Some(cwd)) => {
            vec![status_row(
                "zc-dashboard-label-workspace",
                cwd,
                theme::body_style(),
                label_width,
            )]
        }
        _ => Vec::new(),
    }
}

fn runtime_context_lines(
    code: Option<FocusedRuntimeContext<'_>>,
    chat: Option<FocusedRuntimeContext<'_>>,
    agents: &[AgentStatusEntry],
    label_width: usize,
) -> Vec<Line<'static>> {
    match (code, chat) {
        (Some(code), Some(chat)) if code == chat => {
            runtime_context_block("zc-dashboard-label-context", code, agents, label_width)
        }
        (Some(code), Some(chat)) => {
            let mut lines =
                runtime_context_block("zc-dashboard-label-code-context", code, agents, label_width);
            lines.extend(runtime_context_block(
                "zc-dashboard-label-chat-context",
                chat,
                agents,
                label_width,
            ));
            lines
        }
        (Some(context), None) => runtime_context_block(
            "zc-dashboard-label-code-context",
            context,
            agents,
            label_width,
        ),
        (None, Some(context)) => runtime_context_block(
            "zc-dashboard-label-chat-context",
            context,
            agents,
            label_width,
        ),
        _ => Vec::new(),
    }
}

fn runtime_context_block(
    label_key: &str,
    context: FocusedRuntimeContext<'_>,
    agents: &[AgentStatusEntry],
    label_width: usize,
) -> Vec<Line<'static>> {
    let mut lines = vec![status_row(
        label_key,
        &runtime_context_value(context),
        theme::body_style(),
        label_width,
    )];
    if let Some(queue) = runtime_context_queue_value(context) {
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(label_width + 2)),
            Span::styled(queue, theme::body_style()),
        ]));
    }
    let profile = configured_profile(agents, context.agent_alias)
        .unwrap_or_else(|| crate::i18n::t("zc-dashboard-profile-unavailable"));
    lines.push(Line::from(vec![
        Span::raw(" ".repeat(label_width + 2)),
        Span::styled(
            crate::i18n::t_args("zc-dashboard-runtime-profile", &[("profile", &profile)]),
            theme::dim_style(),
        ),
    ]));
    lines
}

fn configured_profile(agents: &[AgentStatusEntry], alias: &str) -> Option<String> {
    agents
        .iter()
        .find(|agent| agent.alias == alias)
        .and_then(|agent| agent.runtime_profile.as_deref())
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
        .map(str::to_string)
}

fn health_rollup_lines(
    health: Option<&serde_json::Value>,
    label_width: usize,
) -> Vec<Line<'static>> {
    let Some(object) = health.and_then(serde_json::Value::as_object) else {
        return vec![status_row(
            "zc-dashboard-label-health",
            &crate::i18n::t("zc-dashboard-health-unavailable"),
            theme::dim_style(),
            label_width,
        )];
    };

    if let Some(error) = object.get("error").and_then(serde_json::Value::as_str) {
        return vec![status_row(
            "zc-dashboard-label-health",
            &crate::i18n::t_args("zc-dashboard-health-error", &[("error", error)]),
            theme::warn_style(),
            label_width,
        )];
    }

    let Some(components) = object
        .get("components")
        .and_then(serde_json::Value::as_object)
        .filter(|components| !components.is_empty())
    else {
        return vec![status_row(
            "zc-dashboard-label-health",
            &crate::i18n::t("zc-dashboard-health-unavailable"),
            theme::dim_style(),
            label_width,
        )];
    };

    let (mut healthy, mut unhealthy, mut unconfirmed) = (0, 0, 0);
    for component in components.values() {
        match component
            .as_object()
            .and_then(|object| object.get("status"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("ok" | "healthy") => healthy += 1,
            Some("error" | "degraded" | "unhealthy") => unhealthy += 1,
            _ => unconfirmed += 1,
        }
    }

    vec![
        status_row(
            "zc-dashboard-label-health",
            &crate::i18n::t_args(
                "zc-dashboard-health-summary",
                &[
                    ("healthy", &healthy.to_string()),
                    ("unhealthy", &unhealthy.to_string()),
                    ("unconfirmed", &unconfirmed.to_string()),
                ],
            ),
            theme::body_style(),
            label_width,
        ),
        Line::from(vec![
            Span::raw(" ".repeat(label_width + 2)),
            Span::styled(
                crate::i18n::t("zc-dashboard-health-details"),
                theme::dim_style(),
            ),
        ]),
    ]
}

fn runtime_context_queue_value(context: FocusedRuntimeContext<'_>) -> Option<String> {
    if context.queued_messages == 0 {
        return None;
    }
    let count = context.queued_messages.to_string();
    let key = if context.queue_paused {
        "zc-dashboard-context-client-queue-paused"
    } else {
        "zc-dashboard-context-client-queue"
    };
    Some(crate::i18n::t_args(key, &[("count", &count)]))
}

fn runtime_context_value(context: FocusedRuntimeContext<'_>) -> String {
    let mut parts = vec![context.agent_alias.to_string()];
    let provider = context
        .model_provider_ref
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let model = context
        .model
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (provider, model) {
        (Some(provider), Some(model)) => parts.push(format!("{provider} / {model}")),
        (Some(provider), None) => parts.push(provider.to_string()),
        (None, Some(model)) => parts.push(model.to_string()),
        (None, None) => {}
    }
    parts.join(" · ")
}

/// One row per agent with how many of this window's sessions are in each
/// lifecycle state, across both panes, focused or not. The focused session
/// alone would read "idle" while another session of the same agent works.
fn session_state_lines(
    sessions: &[(TurnStatus, String)],
    label_width: usize,
) -> Vec<Line<'static>> {
    use zeroclaw_api::lifecycle::LifecycleState;
    const ORDER: [LifecycleState; 4] = [
        LifecycleState::Blocked,
        LifecycleState::Working,
        LifecycleState::Idle,
        LifecycleState::Done,
    ];
    let mut by_agent: std::collections::BTreeMap<&str, [usize; 4]> =
        std::collections::BTreeMap::new();
    for (status, agent) in sessions {
        let state = status.lifecycle_state();
        if let Some(slot) = ORDER.iter().position(|s| *s == state) {
            by_agent.entry(agent.as_str()).or_default()[slot] += 1;
        }
    }
    by_agent
        .into_iter()
        .enumerate()
        .map(|(index, (agent, counts))| {
            let states = ORDER
                .iter()
                .zip(counts)
                .filter(|(_, count)| *count > 0)
                .map(|(state, count)| {
                    crate::i18n::t_args(
                        "zc-dashboard-session-state-count",
                        &[
                            ("count", &count.to_string()),
                            ("state", &runtime_context_lifecycle_label(*state)),
                        ],
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let value = crate::i18n::t_args(
                "zc-dashboard-session-agent",
                &[("agent", agent), ("states", &states)],
            );
            if index == 0 {
                status_row(
                    "zc-dashboard-label-sessions",
                    &value,
                    theme::body_style(),
                    label_width,
                )
            } else {
                Line::from(vec![
                    Span::raw(" ".repeat(label_width)),
                    Span::styled(value, theme::body_style()),
                ])
            }
        })
        .collect()
}

fn runtime_context_lifecycle_label(state: zeroclaw_api::lifecycle::LifecycleState) -> String {
    let key = match state {
        zeroclaw_api::lifecycle::LifecycleState::Idle => "zc-dashboard-context-idle",
        zeroclaw_api::lifecycle::LifecycleState::Working => "zc-dashboard-context-working",
        zeroclaw_api::lifecycle::LifecycleState::Blocked => "zc-dashboard-context-blocked",
        zeroclaw_api::lifecycle::LifecycleState::Done => "zc-dashboard-context-done",
    };
    crate::i18n::t(key)
}

fn status_row(label_key: &str, value: &str, style: Style, label_width: usize) -> Line<'static> {
    Line::from(vec![
        Span::styled(status_label(label_key, label_width), theme::dim_style()),
        Span::styled(value.to_string(), style),
    ])
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}G", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0}K", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dashboard_tabs_match_visible_labels_and_leave_gaps_inert() {
        use crossterm::event::MouseButton;
        use ratatui::{Terminal, backend::TestBackend};
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local", false);
        let area = Rect::new(3, 1, 120, 18);
        let mut terminal = Terminal::new(TestBackend::new(128, 20)).unwrap();
        let click = |column| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row: area.y,
            modifiers: KeyModifiers::NONE,
        };
        for tab in TABS {
            terminal
                .draw(|frame| dashboard.draw(frame, area, None, None, None, None, None, None, &[]))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (area.x..area.right())
                .map(|x| buffer[(x, area.y)].symbol())
                .collect();
            let label = crate::i18n::t(tab.fluent_key());
            let prefix = row.split_once(&label).expect("visible tab").0;
            let x = area.x + crate::display_width::display_width(prefix) as u16;
            if x > area.x {
                assert!(prefix.ends_with("   "));
                let before = dashboard.tab;
                dashboard.handle_mouse(click(x - 1), area);
                assert!(dashboard.tab == before);
            }
            dashboard.handle_mouse(click(x), area);
            assert!(dashboard.tab == tab, "wrong tab for {label}");
        }
    }

    #[test]
    fn detail_labels_use_display_cells_and_leave_a_gap() {
        assert_eq!(
            detail_line("Persisted Sessions", "14").to_string(),
            "Persisted Sessions 14"
        );
        let row = detail_action_line("配置", "value", "edit").to_string();
        let (label, _) = row.split_once("value").unwrap();
        assert_eq!(crate::display_width::display_width(label), 12);
    }

    // The RPC caps each model independently. Grouping them for display
    // must keep both period totals readable even at the cap.
    #[tokio::test]
    async fn cost_period_caps_paid_and_free_tokens_independently() {
        use ratatui::{Terminal, backend::TestBackend};
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local", false);
        let mut summary: CostSummaryResult = serde_json::from_value(serde_json::json!({
            "session_cost_usd":2.0, "daily_cost_usd":2.0, "monthly_cost_usd":2.0,
            "total_tokens":u64::MAX, "request_count":4,
            "by_model": {
                "a":{"model":"a","cost_usd":1.0,"total_tokens":7,"request_count":1},
                "b":{"model":"b","cost_usd":1.0,"total_tokens":u64::MAX,"request_count":1},
                "c":{"model":"c","cost_usd":0.0,"total_tokens":11,"request_count":1},
                "d":{"model":"d","cost_usd":0.0,"total_tokens":u64::MAX,"request_count":1}
            }
        }))
        .unwrap();
        dashboard.cost = Some(summary.clone());
        dashboard
            .cost_periods
            .push(("Both".into(), summary.clone()));
        summary.by_model.get_mut("d").unwrap().total_tokens = 2;
        dashboard
            .cost_periods
            .push(("Paid".into(), summary.clone()));
        summary.by_model.get_mut("b").unwrap().total_tokens = 3;
        dashboard.cost_periods.push(("Small".into(), summary));

        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| dashboard.draw_cost(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let max = format_tokens(u64::MAX);
        for (label, paid, free) in [
            ("Both", max.as_str(), max.as_str()),
            ("Paid", &max, "13"),
            ("Small", "10", "13"),
        ] {
            let row = (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .find(|row| row.split_whitespace().any(|word| word == label))
                .expect("period row");
            assert!(
                row.split_whitespace()
                    .collect::<Vec<_>>()
                    .windows(5)
                    .any(|fields| fields == [label, "2.0000", paid, free, "4"]),
                "{row}"
            );
        }
    }

    #[test]
    fn cost_period_windows_start_at_utc_midnight_like_the_tracker() {
        use chrono::TimeZone;
        // 2026-10-13 01:24Z is 09:24 at UTC+8: local "today" would start at
        // 2026-10-12T16:00Z and disagree with the tracker's UTC day.
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 10, 13, 1, 24, 0)
            .unwrap();
        let windows = cost_period_windows_at(now);
        let starts: Vec<&str> = windows.iter().map(|(_, from, _)| from.as_str()).collect();
        assert_eq!(
            starts,
            [
                "2026-10-13T00:00:00+00:00",
                "2026-10-01T00:00:00+00:00",
                "2026-10-01T00:00:00+00:00",
                "2026-01-01T00:00:00+00:00",
            ]
        );
        assert!(
            windows
                .iter()
                .all(|(_, _, to)| to == "2026-10-13T01:24:00+00:00")
        );
        assert!(windows[2].0.ends_with('4'), "{}", windows[2].0);
    }

    #[tokio::test]
    async fn disconnect_invalidation_drops_daemon_data() {
        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        dashboard.sessions.push(SessionEntry {
            session_id: "session-1".to_string(),
            session_key: "key-1".to_string(),
            created_at: String::new(),
            last_activity: String::new(),
            message_count: 1,
            agent_alias: None,
            channel_id: None,
            name: None,
        });
        dashboard.agents.push(AgentStatusEntry {
            alias: "default".to_string(),
            enabled: true,
            live_sessions: 1,
            persisted_sessions: 1,
            channels: Vec::new(),
            runtime_profile: None,
        });
        dashboard.sessions_loaded = true;
        dashboard.detail_open = true;

        dashboard.invalidate_daemon_data();

        assert!(dashboard.sessions.is_empty());
        assert!(dashboard.agents.is_empty());
        assert!(!dashboard.sessions_loaded);
        assert!(!dashboard.detail_open);
    }

    #[tokio::test]
    async fn session_list_shortens_non_ascii_session_ids_without_panicking() {
        use ratatui::{Terminal, backend::TestBackend};

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        for (session_id, name) in [
            ("email_jörg_example_com", None),
            ("テスト-session", Some("my session")),
            ("abcdefghijkl", None),
        ] {
            dashboard.sessions.push(SessionEntry {
                session_id: session_id.to_string(),
                session_key: session_id.to_string(),
                created_at: String::new(),
                last_activity: String::new(),
                message_count: 1,
                agent_alias: None,
                channel_id: None,
                name: name.map(str::to_string),
            });
        }
        dashboard.sessions_loaded = true;

        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                dashboard.draw_session_list(frame, area, &[0, 1, 2]);
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let screen = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        // The name column is as wide as the longest name, so the shortened
        // ids are padded to it.
        assert!(screen.contains("email_jö    msgs:1"), "{screen}");
        assert!(screen.contains("my session  msgs:1"), "{screen}");
        assert!(screen.contains("abcdefgh    msgs:1"), "{screen}");
    }

    #[tokio::test]
    async fn session_kill_keeps_detail_open_when_daemon_reports_not_live() {
        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        dashboard.tab = Tab::Sessions;
        dashboard.sessions.push(SessionEntry {
            session_id: "session-1".to_string(),
            session_key: "key-1".to_string(),
            created_at: String::new(),
            last_activity: String::new(),
            message_count: 1,
            agent_alias: None,
            channel_id: None,
            name: None,
        });
        dashboard.session_state.select(Some(0));
        dashboard.detail_open = true;
        dashboard.session_kill_inflight_id = Some("session-1".to_string());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        dashboard.session_kill_rx = Some(rx);
        tx.send(SessionKillUpdate {
            session_id: "session-1".to_string(),
            result: Ok(crate::client::SessionKillResult {
                session_id: "session-1".to_string(),
                killed: false,
            }),
        })
        .unwrap();

        dashboard.drain_session_kill_updates();

        assert!(
            dashboard.detail_open,
            "an unsuccessful kill must keep its detail visible"
        );
        assert!(
            dashboard
                .session_kill_message_for_selected_session()
                .expect("the operator must see the result")
                .text
                .contains("session-1")
        );

        dashboard.sessions.push(SessionEntry {
            session_id: "session-2".to_string(),
            session_key: "key-2".to_string(),
            created_at: String::new(),
            last_activity: String::new(),
            message_count: 1,
            agent_alias: None,
            channel_id: None,
            name: None,
        });
        dashboard.session_state.select(Some(1));
        assert!(
            dashboard
                .session_kill_message_for_selected_session()
                .is_none(),
            "a kill result must not be attributed to a different selected session"
        );
        assert!(
            dashboard.session_kill_message_for_status_line().is_some(),
            "a result for another session must remain visible in the status line"
        );
    }

    #[tokio::test]
    async fn session_kill_success_is_visible_after_closing_detail() {
        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        dashboard.tab = Tab::Sessions;
        dashboard.sessions.push(SessionEntry {
            session_id: "session-1".to_string(),
            session_key: "key-1".to_string(),
            created_at: String::new(),
            last_activity: String::new(),
            message_count: 1,
            agent_alias: None,
            channel_id: None,
            name: None,
        });
        dashboard.session_state.select(Some(0));
        dashboard.detail_open = true;
        dashboard.session_kill_inflight_id = Some("session-1".to_string());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        dashboard.session_kill_rx = Some(rx);
        tx.send(SessionKillUpdate {
            session_id: "session-1".to_string(),
            result: Ok(crate::client::SessionKillResult {
                session_id: "session-1".to_string(),
                killed: true,
            }),
        })
        .unwrap();

        dashboard.drain_session_kill_updates();

        assert!(
            !dashboard.detail_open,
            "a successful kill closes the detail pane"
        );
        assert!(
            dashboard
                .session_kill_message_for_status_line()
                .expect("the successful result must remain visible")
                .text
                .contains("session-1")
        );
    }

    #[tokio::test]
    async fn session_kill_success_reconciles_refreshed_and_reselected_detail() {
        for (tab, remaining_id, should_stay_open) in [
            (Tab::Sessions, None, false),
            (Tab::Sessions, Some("session-2"), true),
            (Tab::Agents, Some("session-1"), true),
        ] {
            let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
            let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
                crate::jsonrpc::RpcOutbound::new(writer_tx),
            )));
            let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
            dashboard.tab = tab;
            dashboard.detail_open = true;
            dashboard.session_messages_id = Some("session-1".to_string());
            // The refresh can remove the killed row, or the operator can select
            // another session/tab before the captured Kill outcome is consumed.
            if let Some(session_id) = remaining_id {
                dashboard.sessions.push(SessionEntry {
                    session_id: session_id.to_string(),
                    session_key: "key-2".to_string(),
                    created_at: String::new(),
                    last_activity: String::new(),
                    message_count: 1,
                    agent_alias: None,
                    channel_id: None,
                    name: None,
                });
            }
            dashboard.session_state.select(Some(0));
            dashboard.session_kill_inflight_id = Some("session-1".to_string());
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            dashboard.session_kill_rx = Some(rx);
            tx.send(SessionKillUpdate {
                session_id: "session-1".to_string(),
                result: Ok(crate::client::SessionKillResult {
                    session_id: "session-1".to_string(),
                    killed: true,
                }),
            })
            .unwrap();

            dashboard.drain_session_kill_updates();

            assert_eq!(
                dashboard.detail_open, should_stay_open,
                "remaining session: {remaining_id:?}"
            );
            if !should_stay_open {
                assert!(dashboard.session_messages_id.is_none());
            }
        }
    }

    #[tokio::test]
    async fn session_kill_without_selection_is_visible_in_status_line() {
        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        dashboard.tab = Tab::Sessions;

        dashboard.kill_selected_session();

        assert!(
            dashboard
                .session_kill_message_for_status_line()
                .expect("the no-selection warning must remain visible")
                .text
                .contains("No session selected")
        );
    }

    #[tokio::test]
    async fn overview_status_scrolls_to_its_last_row_on_a_short_terminal() {
        use ratatui::{Terminal, backend::TestBackend};

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        for alias in ["coder", "support", "reviewer"] {
            dashboard.agents.push(AgentStatusEntry {
                alias: alias.to_string(),
                enabled: true,
                live_sessions: 1,
                persisted_sessions: 1,
                channels: Vec::new(),
                runtime_profile: Some("fast".to_string()),
            });
        }
        let status = status_fixture();
        let health = serde_json::json!({"components": {"a": {"status": "ok"}}});
        let code = FocusedRuntimeContext {
            agent_alias: "coder",
            model_provider_ref: Some("anthropic.code"),
            model: Some("claude-code"),
            queued_messages: 2,
            queue_paused: false,
        };
        let chat = FocusedRuntimeContext {
            agent_alias: "support",
            model_provider_ref: Some("openai.chat"),
            model: Some("gpt-chat"),
            queued_messages: 1,
            queue_paused: true,
        };
        let sessions = vec![
            (TurnStatus::Working, "coder".to_string()),
            (TurnStatus::Idle, "support".to_string()),
            (TurnStatus::Idle, "reviewer".to_string()),
        ];
        // 80x24 terminal: the mode bar, status bar and the dashboard's own
        // tab, status and footer rows leave 19 rows for Overview.
        let mut terminal = Terminal::new(TestBackend::new(80, 19)).unwrap();
        let health_label = crate::i18n::t("zc-dashboard-label-health");
        let mut draw = |dashboard: &mut Dashboard| {
            terminal
                .draw(|frame| {
                    dashboard.draw_overview(
                        frame,
                        frame.area(),
                        Some(&status),
                        Some(&health),
                        Some("/work/code"),
                        Some("/work/chat"),
                        Some(code),
                        Some(chat),
                        &sessions,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let first = draw(&mut dashboard);
        assert!(
            !first.contains(&health_label),
            "fixture must overflow the status box: {first}"
        );
        assert!(
            first.contains(" Agents "),
            "agents box keeps a row: {first}"
        );

        for _ in 0..40 {
            dashboard.overview_scroll = dashboard.overview_scroll.saturating_add(1);
        }
        let scrolled = draw(&mut dashboard);
        assert!(
            scrolled.contains(&health_label),
            "scrolling reaches the last status rows: {scrolled}"
        );
        assert!(
            dashboard.overview_scroll < 40,
            "scroll is clamped to the content"
        );
    }

    fn lines_text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect::<Vec<_>>()
            .join("|")
    }

    fn status_fixture() -> StatusResult {
        StatusResult {
            server_version: "0.8.2".into(),
            protocol_version: 1,
            active_sessions: 2,
            config_dir: Some("/tmp/zc-profile".into()),
            config_file: Some("/tmp/zc-profile/config.toml".into()),
            config_kind: Some("temporary".into()),
            local_ipc_endpoint: Some("/tmp/zc-profile/data/daemon.sock".into()),
        }
    }

    #[test]
    fn overview_status_lines_render_local_socket_not_endpoint() {
        let status = status_fixture();
        let text = lines_text(&overview_status_lines(
            "local:/fallback.sock",
            false,
            &status,
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
        ));

        assert!(
            text.contains(&crate::i18n::t("zc-dashboard-daemon-local")),
            "daemon label: {text}"
        );
        assert!(
            text.contains("/tmp/zc-profile/data/daemon.sock"),
            "local socket: {text}"
        );
        assert!(
            text.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))),
            "client version: {text}"
        );
        assert!(
            !text.contains("/fallback.sock"),
            "daemon socket wins: {text}"
        );
        assert!(
            !text.contains("wss://"),
            "must not render remote endpoint: {text}"
        );
    }

    #[test]
    fn overview_status_lines_render_remote_endpoint_and_insecure_tls() {
        let status = status_fixture();
        let text = lines_text(&overview_status_lines(
            "wss://zero.example.test:9781",
            true,
            &status,
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
        ));

        assert!(
            text.contains(&crate::i18n::t("zc-dashboard-daemon-remote")),
            "daemon label: {text}"
        );
        assert!(
            text.contains("wss://zero.example.test:9781"),
            "remote endpoint: {text}"
        );
        assert!(
            text.contains(&crate::i18n::t("zc-dashboard-label-insecure-tls")),
            "insecure TLS warning: {text}"
        );
        assert!(
            !text.contains("/tmp/zc-profile/data/daemon.sock"),
            "remote view must not label socket as endpoint: {text}"
        );
    }

    #[test]
    fn overview_status_lines_redacts_remote_endpoint_credentials() {
        let status = status_fixture();
        let text = lines_text(&overview_status_lines(
            "wss://user:secret@zero.example.test:9781/rpc?token=abc#frag",
            false,
            &status,
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
        ));

        assert!(
            text.contains("wss://zero.example.test:9781"),
            "safe endpoint: {text}"
        );
        assert!(!text.contains("/rpc"), "must redact path: {text}");
        assert!(!text.contains("user"), "must redact userinfo: {text}");
        assert!(!text.contains("secret"), "must redact password: {text}");
        assert!(!text.contains("token"), "must redact query: {text}");
        assert!(!text.contains("frag"), "must redact fragment: {text}");
    }

    #[test]
    fn overview_status_lines_collapse_shared_workspace() {
        let status = status_fixture();
        let text = lines_text(&overview_status_lines(
            "local:/daemon.sock",
            false,
            &status,
            None,
            Some("/work/shared"),
            Some("/work/shared"),
            None,
            None,
            &[],
            &[],
        ));

        assert!(
            text.contains(&crate::i18n::t("zc-dashboard-label-workspace")),
            "shared workspace row: {text}"
        );
        assert!(!text.contains(&crate::i18n::t("zc-dashboard-label-code-cwd")));
        assert!(!text.contains(&crate::i18n::t("zc-dashboard-label-chat-cwd")));
        assert!(text.contains("/work/shared"), "workspace value: {text}");
    }

    #[test]
    fn overview_status_lines_split_different_workspaces() {
        let status = status_fixture();
        let text = lines_text(&overview_status_lines(
            "local:/daemon.sock",
            false,
            &status,
            None,
            Some("/work/code"),
            Some("/work/chat"),
            None,
            None,
            &[],
            &[],
        ));

        assert!(
            text.contains(&crate::i18n::t("zc-dashboard-label-code-cwd")),
            "code cwd row: {text}"
        );
        assert!(
            text.contains(&crate::i18n::t("zc-dashboard-label-chat-cwd")),
            "chat cwd row: {text}"
        );
        assert!(text.contains("/work/code"), "code cwd value: {text}");
        assert!(text.contains("/work/chat"), "chat cwd value: {text}");
    }

    #[test]
    fn runtime_context_lines_collapse_matching_code_and_chat_sessions() {
        let context = FocusedRuntimeContext {
            agent_alias: "primary",
            model_provider_ref: Some("openai.main"),
            model: Some("gpt-5"),
            queued_messages: 1,
            queue_paused: false,
        };
        let lines = runtime_context_lines(
            Some(context),
            Some(context),
            &[],
            overview_status_label_width(),
        );
        let text = lines_text(&lines);

        assert_eq!(
            lines[0].spans[0].content.trim(),
            crate::i18n::t("zc-dashboard-label-context"),
            "combined context label: {text}"
        );
        assert!(text.contains("primary"), "agent: {text}");
        assert!(text.contains("openai.main / gpt-5"), "route: {text}");
        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-context-client-queue",
                &[("count", "1")],
            )),
            "client queue: {text}"
        );
    }

    #[test]
    fn runtime_context_lines_label_a_single_code_session_as_code() {
        let context = FocusedRuntimeContext {
            agent_alias: "primary",
            model_provider_ref: None,
            model: None,
            queued_messages: 0,
            queue_paused: false,
        };
        let lines = runtime_context_lines(Some(context), None, &[], overview_status_label_width());
        let text = lines_text(&lines);

        assert_eq!(
            lines[0].spans[0].content.trim(),
            crate::i18n::t("zc-dashboard-label-code-context"),
            "single Code context label: {text}"
        );
    }

    #[test]
    fn runtime_context_lines_keep_different_panes_and_paused_queue_distinct() {
        let code = FocusedRuntimeContext {
            agent_alias: "coder",
            model_provider_ref: Some("anthropic.code"),
            model: Some("claude-code"),
            queued_messages: 0,
            queue_paused: false,
        };
        let chat = FocusedRuntimeContext {
            agent_alias: "support",
            model_provider_ref: Some("openai.chat"),
            model: Some("gpt-chat"),
            queued_messages: 2,
            queue_paused: true,
        };
        let lines =
            runtime_context_lines(Some(code), Some(chat), &[], overview_status_label_width());
        let text = lines_text(&lines);

        assert!(text.contains(&crate::i18n::t("zc-dashboard-label-code-context")));
        assert!(text.contains(&crate::i18n::t("zc-dashboard-label-chat-context")));
        assert!(text.contains("coder"), "code agent: {text}");
        assert!(text.contains("support"), "chat agent: {text}");
        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-context-client-queue-paused",
                &[("count", "2")],
            )),
            "paused client queue: {text}"
        );
        assert!(
            lines.iter().all(|line| line.width() <= 78),
            "runtime context rows must fit the 78-cell inner width of an 80-column status box: {text}"
        );
    }

    #[test]
    fn runtime_context_profiles_follow_aliases_and_unmatched_contexts_are_unavailable() {
        let code = FocusedRuntimeContext {
            agent_alias: "coder",
            model_provider_ref: None,
            model: None,
            queued_messages: 0,
            queue_paused: false,
        };
        let chat = FocusedRuntimeContext {
            agent_alias: "missing",
            ..code
        };
        let agents = vec![AgentStatusEntry {
            alias: "coder".to_string(),
            enabled: true,
            runtime_profile: Some("  fast  ".to_string()),
            live_sessions: 0,
            persisted_sessions: 0,
            channels: Vec::new(),
        }];

        let lines = runtime_context_lines(
            Some(code),
            Some(chat),
            &agents,
            overview_status_label_width(),
        );
        let text = lines_text(&lines);

        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-runtime-profile",
                &[("profile", "fast")],
            )),
            "matched alias profile: {text}"
        );
        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-runtime-profile",
                &[(
                    "profile",
                    &crate::i18n::t("zc-dashboard-profile-unavailable")
                )],
            )),
            "unmatched alias profile: {text}"
        );
        let blank_profile = AgentStatusEntry {
            alias: "coder".to_string(),
            enabled: true,
            runtime_profile: Some("  ".to_string()),
            live_sessions: 0,
            persisted_sessions: 0,
            channels: Vec::new(),
        };
        assert_eq!(configured_profile(&[blank_profile], "coder"), None);
    }

    #[test]
    fn session_state_lines_count_each_agents_sessions_by_state() {
        let row = |agent: &str, states: &[(&str, &str)]| {
            let states = states
                .iter()
                .map(|(n, key)| {
                    crate::i18n::t_args(
                        "zc-dashboard-session-state-count",
                        &[("count", n), ("state", &crate::i18n::t(key))],
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            crate::i18n::t_args(
                "zc-dashboard-session-agent",
                &[("agent", agent), ("states", &states)],
            )
        };
        let mut sessions = vec![
            (TurnStatus::Idle, "fable".to_string()),
            (TurnStatus::Working, "fable".to_string()),
            (TurnStatus::Idle, "ox".to_string()),
            (TurnStatus::WaitingForApproval, "ox".to_string()),
        ];
        let lines = session_state_lines(&sessions, overview_status_label_width());
        let text = lines_text(&lines);
        assert_eq!(lines.len(), 2, "one row per agent: {text}");
        assert_eq!(
            lines[0].spans[0].content.trim(),
            crate::i18n::t("zc-dashboard-label-sessions")
        );
        assert!(
            text.contains(&row(
                "fable",
                &[
                    ("1", "zc-dashboard-context-working"),
                    ("1", "zc-dashboard-context-idle")
                ]
            )),
            "fable counts: {text}"
        );
        assert!(
            text.contains(&row(
                "ox",
                &[
                    ("1", "zc-dashboard-context-blocked"),
                    ("1", "zc-dashboard-context-idle")
                ]
            )),
            "ox counts: {text}"
        );

        sessions[1].0 = TurnStatus::Idle;
        let text = lines_text(&session_state_lines(
            &sessions,
            overview_status_label_width(),
        ));
        assert!(
            text.contains(&row("fable", &[("2", "zc-dashboard-context-idle")])),
            "finished turn moves to idle: {text}"
        );
        assert!(session_state_lines(&[], overview_status_label_width()).is_empty());
    }

    #[test]
    fn health_rollup_keeps_unknown_and_missing_component_states_unconfirmed() {
        let health = serde_json::json!({
            "components": {
                "healthy": {"status": "ok"},
                "failed": {"status": "error"},
                "starting": {"status": "starting"},
                "unknown": {"status": "other"},
                "missing": {}
            }
        });
        let lines = health_rollup_lines(Some(&health), overview_status_label_width());
        let text = lines_text(&lines);

        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-health-summary",
                &[("healthy", "1"), ("unhealthy", "1"), ("unconfirmed", "3")],
            )),
            "health counts: {text}"
        );
        assert!(text.contains(&crate::i18n::t("zc-dashboard-health-details")));

        let empty = serde_json::json!({"components": {}});
        assert!(
            lines_text(&health_rollup_lines(
                Some(&empty),
                overview_status_label_width()
            ))
            .contains(&crate::i18n::t("zc-dashboard-health-unavailable"))
        );

        let error = serde_json::json!({"error": "snapshot failed"});
        assert!(
            lines_text(&health_rollup_lines(
                Some(&error),
                overview_status_label_width()
            ))
            .contains(&crate::i18n::t_args(
                "zc-dashboard-health-error",
                &[("error", "snapshot failed")],
            ))
        );
    }

    #[test]
    fn overview_status_lines_render_cpu_loading_before_sample() {
        let status = status_fixture();
        let health = serde_json::json!({
            "process": {
                "rss_bytes": 1_048_576_u64,
                "system_ram_total_bytes": 4_194_304_u64,
                "num_cpus": 8_u64
            }
        });
        let text = lines_text(&overview_status_lines(
            "local:/daemon.sock",
            false,
            &status,
            Some(&health),
            None,
            None,
            None,
            None,
            &[],
            &[],
        ));

        let daemon_memory = crate::i18n::t("zc-dashboard-label-daemon-memory");
        let daemon_cpu = crate::i18n::t("zc-dashboard-label-daemon-cpu");
        assert!(text.contains(&daemon_memory), "daemon memory label: {text}");
        assert!(text.contains(&daemon_cpu), "daemon CPU label: {text}");
        assert!(text.contains("1.0M / 4.0M (25.0%)"), "memory: {text}");
        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-cpu-with-cores",
                &[
                    ("cpu", &crate::i18n::t("zc-dashboard-loading")),
                    ("cores", "8"),
                ],
            )),
            "cpu loading: {text}"
        );
    }

    #[test]
    fn overview_status_lines_align_values_after_widest_label() {
        let status = status_fixture();
        let health = serde_json::json!({
            "process": {
                "rss_bytes": 1_048_576_u64,
                "system_ram_total_bytes": 4_194_304_u64,
                "cpu_percent": 12.345_f64,
                "num_cpus": 8_u64
            }
        });
        let lines = overview_status_lines(
            "local:/daemon.sock",
            false,
            &status,
            Some(&health),
            Some("/work/code"),
            Some("/work/chat"),
            None,
            None,
            &[],
            &[],
        );
        let value_columns = lines
            .iter()
            .filter(|line| line.spans.len() > 1)
            .map(|line| crate::display_width::display_width(line.spans[0].content.as_ref()))
            .collect::<Vec<_>>();

        assert!(!value_columns.is_empty());
        assert!(
            value_columns
                .iter()
                .all(|column| *column == value_columns[0]),
            "status values must share a column: {value_columns:?}"
        );
        let daemon_memory_width = crate::display_width::display_width(&crate::i18n::t(
            "zc-dashboard-label-daemon-memory",
        ));
        assert!(
            value_columns[0] > daemon_memory_width,
            "widest label must retain a separating cell"
        );
    }

    #[test]
    fn padded_status_label_uses_terminal_cell_width() {
        let padded = padded_status_label("守护进程内存", 16);

        assert_eq!(crate::display_width::display_width(&padded), 16);
        assert!(padded.ends_with(' '));
    }

    #[test]
    fn status_label_width_handles_translated_labels_longer_than_default() {
        let width = status_label_width(["Disponibilité", "PID"]);

        assert_eq!(width, 14);
        assert_eq!(
            crate::display_width::display_width(&padded_status_label("Disponibilité", width)),
            width
        );
        assert_eq!(
            crate::display_width::display_width(&padded_status_label("PID", width)),
            width
        );
    }

    #[test]
    fn health_status_lines_use_catalogue_labels_and_align_values() {
        let health = serde_json::json!({
            "uptime_seconds": 60_u64,
            "pid": 1234_u64,
        });
        let lines = health_status_lines(health.as_object().expect("health object"));

        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0].spans[0].content.as_ref(),
            status_label("zc-dashboard-label-uptime", health_status_label_width())
        );
        assert_eq!(
            lines[1].spans[0].content.as_ref(),
            status_label("zc-dashboard-label-pid", health_status_label_width())
        );
        assert_eq!(lines[0].spans[1].content.as_ref(), "1m");
        assert_eq!(lines[1].spans[1].content.as_ref(), "1234");

        let value_columns = lines
            .iter()
            .map(|line| crate::display_width::display_width(line.spans[0].content.as_ref()))
            .collect::<Vec<_>>();
        assert_eq!(value_columns[0], value_columns[1]);
        assert!(
            value_columns[0]
                > crate::display_width::display_width(&crate::i18n::t("zc-dashboard-label-uptime")),
            "translated uptime label must retain a separating cell"
        );
    }

    #[test]
    fn overview_status_lines_render_cpu_value_with_core_count() {
        let status = status_fixture();
        let health = serde_json::json!({
            "process": {
                "cpu_percent": 12.345_f64,
                "num_cpus": 8_u64
            }
        });
        let text = lines_text(&overview_status_lines(
            "local:/daemon.sock",
            false,
            &status,
            Some(&health),
            None,
            None,
            None,
            None,
            &[],
            &[],
        ));

        assert!(
            text.contains(&crate::i18n::t_args(
                "zc-dashboard-cpu-with-cores",
                &[("cpu", "12.3%"), ("cores", "8")],
            )),
            "cpu value: {text}"
        );
    }

    #[test]
    fn org_section_absent_renders_nothing() {
        // Absent snapshot (cost/org -> Ok(None), no error): the org section
        // is omitted entirely so the Cost tab shows only local usage.
        assert!(org_section_lines(None, None, 0.5).is_empty());
    }

    #[test]
    fn org_section_broken_surfaces_error_not_silence() {
        // Present-but-broken snapshot (cost/org RPC error): must surface a
        // visible warning rather than render identically to an absent one.
        let lines = org_section_lines(None, Some("snapshot unreadable"), 0.5);
        assert!(!lines.is_empty(), "broken snapshot must render a section");
        let text = lines_text(&lines);
        assert!(text.contains("snapshot unreadable"), "got: {text}");
    }

    #[test]
    fn org_section_present_renders_billed_rows() {
        let org = crate::client::OrgCost {
            year: 2026,
            generated: "2026-06-29".into(),
            org_label: Some("Acme".into()),
            org: Some(crate::client::OrgScopeStat {
                ytd_cost_usd: 1234.0,
                ytd_tokens: 5_000_000,
                monthly: vec![],
            }),
            personal: None,
        };
        let text = lines_text(&org_section_lines(Some(&org), None, 0.5));
        assert!(text.contains("Acme"), "org label: {text}");
        assert!(text.contains("1234"), "YTD cost: {text}");
    }

    #[test]
    fn truncate_does_not_panic_on_multibyte_boundary() {
        // Regression: byte-index slicing panicked when the byte length exceeded
        // `max` but `max` landed inside a multi-byte char. This 35-char CJK
        // string is 105 bytes, so `&s[..40]` used to panic mid-character even
        // though the string is well under the 40-*character* budget.
        let s = "用户询问桌面文件列表，助手列出了桌面上的文件夹和文件，包括名称和大小。";
        assert_eq!(s.chars().count(), 35);
        assert!(s.len() > 40);
        // Under the character budget -> returned unchanged, no panic.
        assert_eq!(truncate(s, 40), s);
    }

    #[test]
    fn truncate_multibyte_at_char_boundary() {
        // Over the character budget: truncates on a char boundary and appends
        // the ellipsis without panicking.
        let s = "一二三四五六七八九十甲乙丙丁";
        let result = truncate(s, 10);
        assert_eq!(result, "一二三四五六七八九十...");
        assert_eq!(result.chars().count(), 13);
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        // 10 CJK chars (30 bytes) must not be truncated at a max of 20 chars.
        let s = "一二三四五六七八九十";
        assert_eq!(truncate(s, 20), s);
    }

    #[test]
    fn truncate_short_ascii_unchanged() {
        assert_eq!(truncate("hello", 40), "hello");
    }

    #[test]
    fn truncate_long_ascii() {
        let s = "a".repeat(50);
        let result = truncate(&s, 40);
        assert_eq!(result, format!("{}...", "a".repeat(40)));
    }

    #[test]
    fn truncate_uses_first_line_only() {
        assert_eq!(truncate("first\nsecond", 40), "first");
    }

    #[test]
    fn short_session_id_keeps_eight_characters_on_a_char_boundary() {
        assert_eq!(short_session_id("abcdefghijkl"), "abcdefgh");
        assert_eq!(short_session_id("abc"), "abc");
        assert_eq!(short_session_id(""), "");
        assert_eq!(short_session_id("email_jörg_example_com"), "email_jö");
        assert_eq!(short_session_id("テスト-session"), "テスト-sess");
    }

    #[test]
    fn format_duration_ms_scales_units() {
        assert_eq!(format_duration_ms(None), "-");
        assert_eq!(format_duration_ms(Some(42)), "42ms");
        assert_eq!(format_duration_ms(Some(1_500)), "1.5s");
        assert_eq!(format_duration_ms(Some(90_000)), "1.5m");
    }

    #[test]
    fn budget_three_columns_keeps_full_width_when_everything_fits() {
        assert_eq!(budget_three_columns(60, 2, 20, 14, 12), (20, 14, 12));
    }

    #[test]
    fn budget_three_columns_shrinks_secondary_columns_first() {
        // 24 avail minus two 2-cell gaps leaves a 20-cell budget. The main
        // column keeps its full budget while the secondary columns drop out.
        assert_eq!(budget_three_columns(24, 2, 24, 14, 12), (20, 0, 0));
        // The main column wins even when it is the one that exceeds the budget.
        assert_eq!(
            budget_three_columns(18, 2, 20, 8, 4),
            (14, 0, 0),
            "main column stays visible; secondary columns drop first"
        );
    }

    #[test]
    fn budget_three_columns_keeps_main_column_space_on_micro_budgets() {
        // The 40-column-detail case: 12 cells left after the insets, marker
        // and gaps. The main column must not be erased even though every
        // secondary column has a natural width.
        assert_eq!(budget_three_columns(16, 2, 12, 8, 4), (12, 0, 0));
        // Truly tiny budgets keep a truncated main column rather than
        // starving it to zero.
        assert_eq!(budget_three_columns(6, 2, 6, 4, 4).0, 2);
        assert_eq!(budget_three_columns(0, 2, 5, 4, 3), (0, 0, 0));
    }

    #[tokio::test]
    async fn cron_list_uses_wide_terminal_with_aligned_columns_and_no_collisions() {
        use ratatui::{Terminal, backend::TestBackend};

        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel(1);
        let rpc = Arc::new(RpcClient::with_rpc(Arc::new(
            crate::jsonrpc::RpcOutbound::new(writer_tx),
        )));
        let mut dashboard = Dashboard::new(rpc, "local:/daemon.sock", false);
        dashboard.cron_jobs = vec![
            CronJobEntry {
                id: "job-1".into(),
                schedule: CronSchedule::Cron {
                    expr: "0 2 * * *".into(),
                    tz: Some("UTC".into()),
                },
                command: "./scripts/nightly-backup.sh --verify".into(),
                prompt: None,
                name: Some("nightly-workspace-cleanup-audit".into()),
                agent_alias: "ops-assistant".into(),
                enabled: true,
                created_at: "2026-01-01T00:00:00Z".into(),
                next_run: "2026-12-15T02:00:00Z".into(),
                last_run: Some("2026-12-14T02:00:00Z".into()),
                last_status: Some("ok".into()),
                last_output: None,
            },
            CronJobEntry {
                id: "job-2".into(),
                schedule: CronSchedule::Every { every_ms: 300_000 },
                command: String::new(),
                prompt: Some("Summarize open alerts".into()),
                name: Some("alerts".into()),
                agent_alias: "default".into(),
                enabled: false,
                created_at: "2026-01-01T00:00:00Z".into(),
                next_run: "2026-12-14T12:05:00Z".into(),
                last_run: Some("2026-12-14T12:00:00Z".into()),
                last_status: Some("error".into()),
                last_output: None,
            },
        ];

        let mut wide = Terminal::new(TestBackend::new(160, 8)).unwrap();
        wide.draw(|frame| dashboard.draw_cron(frame, frame.area()))
            .unwrap();
        let buf = wide.backend().buffer();
        let row_str =
            |y: u16| -> String { (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect() };
        let row0 = row_str(1);
        let row1 = row_str(2);

        // Wide terminal keeps the long name (>20) and long agent (>12) intact with
        // explicit gaps, aligned columns, and extra status/next/preview columns.
        assert!(row0.contains("nightly-workspace-cleanup-audit  ops-assistant  0 2 * * *"));
        assert!(row0.contains("ok"));
        assert!(row0.contains("next 2026-12-15T02:00:00Z"));
        assert!(row0.contains("./scripts/nightly-backup.sh --verify"));
        assert!(row1.contains("Summarize open alerts"));

        let col_of = |row: &str, needle: &str| -> Option<usize> {
            row.find(needle)
                .map(|idx| crate::display_width::display_width(&row[..idx]))
        };

        // Columns align vertically across rows by display column.
        assert_eq!(col_of(&row0, "ops-assistant"), col_of(&row1, "default"));
        assert_eq!(col_of(&row0, "0 2 * * *"), col_of(&row1, "every 300s"));
        assert_eq!(col_of(&row0, "ok"), col_of(&row1, "error"));
        assert_eq!(
            col_of(&row0, "next 2026-12-15T02:00:00Z"),
            col_of(&row1, "next 2026-12-14T12:05:00Z")
        );

        // Narrow terminal still keeps columns aligned and never collides.
        let mut narrow = Terminal::new(TestBackend::new(50, 8)).unwrap();
        narrow
            .draw(|frame| dashboard.draw_cron(frame, frame.area()))
            .unwrap();
        let nbuf = narrow.backend().buffer();
        let nrow_str = |y: u16| -> String {
            (0..nbuf.area.width)
                .map(|x| nbuf[(x, y)].symbol())
                .collect()
        };
        let nrow0 = nrow_str(1);
        let nrow1 = nrow_str(2);
        // Narrow terminal keeps the main (name) column visible and drops the
        // optional tail columns first: both rows still name their job and keep
        // the agent column vertically aligned.
        assert!(nrow0.contains("nightly-workspace-cleanup-audit"));
        assert!(nrow1.contains("alerts"));
        let leading_col = col_of(&nrow0, "ops-").expect("narrow agent column rendered");
        assert_eq!(Some(leading_col), col_of(&nrow1, "default"));
        assert!(!nrow0.contains("next "));
    }
}

use std::sync::Arc;

use crossterm::event::{KeyEvent, MouseEvent};
use ratatui::layout::Rect;

use crate::chat;
use crate::client::RpcClient;

/// ACP pane — displayed as "Code" in the UI; internal name kept for historical reasons.
pub(crate) struct Acp {
    inner: chat::Chat,
}

impl Acp {
    #[cfg(test)]
    pub(crate) fn from_chat_for_test(inner: chat::Chat) -> Self {
        Self { inner }
    }

    #[cfg(test)]
    pub(crate) fn new(rpc: Arc<RpcClient>) -> Self {
        Self::new_with_max_tracked_sessions(
            rpc,
            crate::config::DEFAULT_MAX_TRACKED_SESSIONS_PER_PANE,
        )
    }

    pub(crate) fn new_with_max_tracked_sessions(
        rpc: Arc<RpcClient>,
        max_tracked_sessions_per_pane: usize,
    ) -> Self {
        Self {
            inner: chat::Chat::new_with_max_tracked_sessions(
                rpc,
                chat::PaneKind::Acp,
                max_tracked_sessions_per_pane,
            ),
        }
    }

    pub(crate) async fn init(&mut self) -> anyhow::Result<()> {
        self.inner.init().await
    }

    pub(crate) fn set_resume_sessions(&mut self, entries: Vec<chat::ResumeEntry>) {
        self.inner.set_resume_sessions(entries);
    }

    pub(crate) fn resume_entries(&self) -> Vec<chat::ResumeEntry> {
        self.inner.resume_entries()
    }

    pub(crate) fn commit_reconnect_handoff(&mut self) {
        self.inner.commit_reconnect_handoff();
    }

    pub(crate) fn cleanup_active_turn_on_disconnect(&mut self) {
        self.inner.cleanup_active_turn_on_disconnect();
    }

    /// Reclaim only dispatched clipboard temporaries during a normal TUI exit.
    pub(crate) fn cleanup_active_turn_on_shutdown(&mut self) {
        self.inner.cleanup_active_turn_on_shutdown();
    }

    pub(crate) fn terminal_statuses(&self) -> Vec<(crate::turn_status::TurnStatus, String)> {
        self.inner.terminal_statuses()
    }

    pub(crate) fn session_summaries(&self) -> Vec<chat::SidebarSessionSummary> {
        self.inner.session_summaries()
    }

    pub(crate) fn take_session_replacements(&mut self) -> Vec<(String, String)> {
        self.inner.take_session_replacements()
    }

    pub(crate) fn owns_session(&self, session_id: &str) -> bool {
        self.inner.owns_session(session_id)
    }

    pub(crate) fn try_install_elicitation(
        &mut self,
        request: crate::client::RpcInboundRequest,
    ) -> chat::ElicitationRouting {
        self.inner.try_install_elicitation(request)
    }

    pub(crate) fn note_elicitation_drop(&mut self) {
        self.inner.note_elicitation_drop();
    }

    #[cfg(test)]
    pub(crate) fn activate_session_for_test(&mut self, session_id: &str) {
        self.inner.activate_session_for_test(session_id);
    }

    #[cfg(test)]
    pub(crate) fn begin_transcript_drag_for_test(&mut self, move_pointer: bool) {
        self.inner.begin_transcript_drag_for_test(move_pointer);
    }

    #[cfg(test)]
    pub(crate) fn transcript_selected_text_for_test(&self) -> Option<String> {
        self.inner.transcript_selected_text_for_test()
    }

    #[cfg(test)]
    pub(crate) fn has_pending_elicitation_for_test(&self) -> bool {
        self.inner.has_pending_elicitation_for_test()
    }

    pub(crate) async fn focus_session(&mut self, session_id: &str) -> bool {
        self.inner.focus_session(session_id).await
    }

    pub(crate) fn finish_mouse_drag(&mut self) {
        self.inner.finish_mouse_drag();
    }

    pub(crate) fn finish_transcript_drag_if_released(&mut self, mouse: &MouseEvent) {
        self.inner.finish_transcript_drag_if_released(mouse);
    }

    pub(crate) async fn add_agent_session(&mut self, agent_alias: &str) {
        self.inner.add_agent_session(agent_alias).await;
    }

    /// Close one tracked Code session while preserving its durable history.
    pub(crate) async fn close_session(&mut self, session_id: &str) -> bool {
        self.inner.close_session(session_id).await
    }

    pub(crate) fn on_pane_blur(&mut self) {
        self.inner.on_pane_blur();
    }

    pub(crate) fn arm_provider_confirmation(
        &mut self,
        discard_buffered_input: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.inner.arm_provider_confirmation(discard_buffered_input)
    }

    pub(crate) async fn refresh_if_inactive(&mut self) {
        self.inner.refresh_if_inactive().await;
    }

    pub(crate) fn tick_transport_events(&mut self) {
        self.inner.tick_transport_events();
    }

    pub(crate) fn has_pending_transport_events(&self) -> bool {
        self.inner.has_pending_transport_events()
    }

    pub(crate) fn draw_with_dock(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        queue_area: Option<Rect>,
        plan_area: Option<Rect>,
    ) {
        self.inner
            .draw_with_dock(frame, area, queue_area, plan_area);
    }

    pub(crate) fn draw_dock_overlay(&self, frame: &mut ratatui::Frame) {
        self.inner.draw_dock_overlay(frame);
    }

    pub(crate) fn context_menu_open(&self) -> bool {
        self.inner.context_menu_open()
    }

    pub(crate) async fn handle_queue_mouse(&mut self, mouse: MouseEvent, area: Rect) {
        self.inner.handle_queue_mouse(mouse, area).await;
    }

    pub(crate) async fn handle_context_menu_mouse(&mut self, mouse: MouseEvent) -> bool {
        self.inner.handle_context_menu_mouse(mouse).await
    }

    pub(crate) fn plan_visible(&self) -> bool {
        self.inner.plan_visible()
    }

    pub(crate) fn current_session_id(&self) -> Option<&str> {
        self.inner.current_session_id()
    }

    pub(crate) fn set_plan_visible(&mut self, visible: bool) {
        self.inner.set_plan_visible(visible);
    }

    pub(crate) fn take_plan_toggle_request(&mut self) -> bool {
        self.inner.take_plan_toggle_request()
    }

    pub(crate) async fn handle_key(
        &mut self,
        key: KeyEvent,
        term: &mut crate::config_manager::Term,
    ) -> bool {
        self.inner.handle_key(key, term).await
    }

    pub(crate) fn wants_text_input(&self) -> bool {
        self.inner.wants_text_input()
    }

    pub(crate) fn claims_pane_navigation(&self, key: &KeyEvent) -> bool {
        self.inner.claims_pane_navigation(key)
    }

    pub(crate) fn claims_session_shortcut(&self, key: &KeyEvent) -> bool {
        self.inner.claims_session_shortcut(key)
    }

    pub(crate) fn clear_input(&mut self) {
        self.inner.clear_input();
    }

    pub(crate) fn in_browse_mode(&self) -> bool {
        self.inner.in_browse_mode()
    }

    pub(crate) fn wants_quit_chord(&self, key: &KeyEvent) -> bool {
        self.inner.wants_quit_chord(key)
    }

    pub(crate) fn copy_composer_selection(&mut self, key: &KeyEvent) -> bool {
        self.inner.copy_composer_selection(key)
    }

    pub(crate) fn take_help_request(&mut self) -> bool {
        self.inner.take_help_request()
    }

    pub(crate) fn take_add_session_request(&mut self) -> bool {
        self.inner.take_add_session_request()
    }

    pub(crate) fn exit_browse_mode(&mut self) {
        self.inner.exit_browse_mode();
    }

    pub(crate) async fn handle_mouse(&mut self, mouse: MouseEvent, area: Rect) {
        self.inner.handle_mouse(mouse, area).await;
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        self.inner.handle_paste(text);
    }

    pub(crate) fn ctx_tokens(&self) -> (Option<u64>, Option<String>, Option<u64>, Option<u64>) {
        self.inner.ctx_tokens()
    }

    pub(crate) fn selected_agent(&self) -> Option<&str> {
        self.inner.selected_agent()
    }

    pub(crate) fn focused_runtime_context(&self) -> Option<chat::FocusedRuntimeContext<'_>> {
        self.inner.focused_runtime_context()
    }

    pub(crate) fn current_cwd(&self) -> Option<&str> {
        self.inner.current_cwd()
    }

    pub(crate) fn info_message(&mut self) -> Option<&crate::widgets::InfoMessage> {
        self.inner.info_message()
    }
}

impl crate::widgets::HelpContext for Acp {
    fn help_context(&self) -> crate::widgets::HelpNode {
        self.inner.help_context()
    }
}

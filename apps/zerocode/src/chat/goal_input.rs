//! A Goal question is a view of a durable pause, never an inbound RPC request.
//! The session owns the receiver: replacing a session, reconnecting or seeing
//! a newer lifecycle event drops the only route back from a stale status read.
use super::*;
use crate::keymap::ModalAction;
use crate::wire::{GoalPendingInput, GoalQueuedControl, GoalResponse};

#[derive(Debug, Default)]
enum Refresh {
    #[default]
    Needed,
    Waiting(oneshot::Receiver<Option<GoalPendingInput>>),
    Idle,
}

#[derive(Debug, Default)]
pub(super) struct GoalInput {
    refresh: Refresh,
    pub(super) visible: Option<GoalSelector>,
    dismissed: Option<String>,
    // Queued resume acknowledges submission, not the durable transition.
    // Its old pause can still be returned by a concurrent status read.
    submitted: Option<String>,
}

#[derive(Debug)]
pub(super) struct GoalSelector {
    pub(super) input: GoalPendingInput,
    pub(super) cursor: usize,
    /// Never submit an unseen choice (including a new request under a
    /// queued Enter key or a label clipped by a small terminal).
    pub(super) confirmable: bool,
}

fn selectable(response: GoalResponse) -> Option<GoalPendingInput> {
    let GoalResponse::Status(status) = response else {
        return None;
    };
    let input = *status.pending_input?;
    // Never silently change an offered answer to make it terminal-safe.
    // The durable assistant message and manual resume remain available.
    (status.status == "paused"
        && status.pause_reason.as_deref() == Some("needs_user_input")
        && status.resumable
        && !input.request_id.trim().is_empty()
        && !input.choices.is_empty()
        && input.question.len() + input.choices.iter().map(String::len).sum::<usize>()
            <= TOOL_EXPANDED_MAX_BYTES
        && std::iter::once(&input.question)
            .chain(&input.choices)
            .all(|s| {
                !s.trim().is_empty()
                    && !s.chars().any(|c| {
                        (c.is_control() && c != '\n')
                            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                    })
            }))
    .then_some(input)
}

impl GoalInput {
    pub(super) fn refresh(&mut self) {
        self.refresh = Refresh::Needed;
    }

    pub(super) fn submission_failed(&mut self) {
        self.submitted = None;
        self.refresh();
    }

    pub(super) fn duplicate_confirm(&self, key: &KeyEvent) -> bool {
        self.submitted.is_some() && ModalAction::from_chord(key) == Some(ModalAction::Confirm)
    }

    pub(super) fn clear(&mut self) {
        *self = Self {
            refresh: Refresh::Idle,
            ..Self::default()
        };
    }

    pub(super) fn observe(&mut self, response: &GoalResponse) {
        match response {
            GoalResponse::Resumed(_)
            | GoalResponse::Started(_)
            | GoalResponse::Cancelled(_)
            | GoalResponse::AlreadyCancelled(_)
            | GoalResponse::Terminal(_)
            | GoalResponse::Disabled
            | GoalResponse::SessionUnavailable
            | GoalResponse::NoCurrentGoal
            | GoalResponse::ObjectiveUpdated => self.clear(),
            GoalResponse::Queued(GoalQueuedControl::Resume) => {
                self.visible = None;
                self.refresh = Refresh::Idle;
            }
            // Command replies can race lifecycle events. Only a fresh read
            // issued after the event may install an interactive request.
            GoalResponse::Status(_) => self.refresh(),
            GoalResponse::Stale => self.submission_failed(),
            _ => {}
        }
    }

    fn tick(&mut self, rpc: &Arc<RpcClient>, session_id: &str) {
        match &mut self.refresh {
            Refresh::Idle => {}
            Refresh::Needed => {
                let (mut tx, rx) = oneshot::channel();
                self.refresh = Refresh::Waiting(rx);
                let rpc = Arc::clone(rpc);
                let session_id = session_id.to_owned();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = tx.closed() => {}
                        result = rpc.session_goal(&session_id, "/goal status", None) => {
                            let _ = tx.send(result.ok().and_then(|r| selectable(r.response)));
                        }
                    }
                });
            }
            Refresh::Waiting(rx) => {
                let input = match rx.try_recv() {
                    Err(oneshot::error::TryRecvError::Empty) => return,
                    Err(oneshot::error::TryRecvError::Closed) => None,
                    Ok(input) => input,
                };
                self.refresh = Refresh::Idle;
                if self.visible.as_ref().map(|s| &s.input) == input.as_ref() {
                    return;
                }
                self.visible = input
                    .filter(|input| {
                        self.dismissed.as_ref() != Some(&input.request_id)
                            && self.submitted.as_ref() != Some(&input.request_id)
                    })
                    .map(|input| GoalSelector {
                        input,
                        cursor: 0,
                        confirmable: false,
                    });
            }
        }
    }

    pub(super) fn key(&mut self, key: &KeyEvent) -> Option<(String, String)> {
        let selector = self.visible.as_mut()?;
        match ModalAction::from_chord(key) {
            Some(ModalAction::Up) => {
                selector.cursor = selector.cursor.saturating_sub(1);
                selector.confirmable = false;
            }
            Some(ModalAction::Down) if selector.cursor + 1 < selector.input.choices.len() => {
                selector.cursor += 1;
                selector.confirmable = false;
            }
            Some(ModalAction::Cancel) => {
                self.dismissed = self
                    .visible
                    .take()
                    .map(|selector| selector.input.request_id);
            }
            Some(ModalAction::Confirm) if selector.confirmable => {
                let selector = self.visible.take()?;
                let choice = selector.input.choices.get(selector.cursor)?;
                self.refresh = Refresh::Idle;
                self.submitted = Some(selector.input.request_id.clone());
                return Some((selector.input.request_id, format!("/goal resume {choice}")));
            }
            _ => {}
        }
        None
    }
}

impl ChatState {
    pub(super) fn goal_selector(&self) -> Option<&GoalSelector> {
        if self.pending_elicitation.is_some()
            || self.pending_approval.is_some()
            || self.model_picker.is_open()
            || !matches!(self.session_overlay, SessionOverlay::None)
            || self.context_menu.is_some()
            || self.input_bar.has_file_explorer()
            || self.input_bar.has_attachment_manager()
        {
            return None;
        }
        self.goal_input.visible.as_ref()
    }

    pub(super) fn has_choice_overlay(&self) -> bool {
        self.pending_elicitation.is_some() || self.goal_selector().is_some()
    }
}

impl Chat {
    pub(super) fn tick_goal_input(&mut self) {
        if self.pane_kind != PaneKind::Chat || !self.rpc.goal_input_selection {
            return;
        }
        let connected = matches!(
            self.rpc.connection_state(),
            crate::client::ConnectionState::Connected
        );
        let tick = |state: &mut ChatState| {
            if !connected
                || matches!(
                    state.last_error,
                    Some(SessionError::SessionLost | SessionError::ResyncFailed)
                )
                || self
                    .session_resync_in_flight
                    .contains_key(&state.session_id)
            {
                state.goal_input.visible = None;
                state.goal_input.refresh();
            } else if !self.goal_launch_pending.contains_key(&state.session_id) {
                state.goal_input.tick(&self.rpc, &state.session_id);
            }
        };
        if let ChatPhase::Active(state) = &mut self.phase {
            tick(state);
        }
        for state in &mut self.background {
            tick(state);
        }
    }

    pub(super) fn send_goal_command(
        &mut self,
        session_id: String,
        command: String,
        expected_request_id: Option<String>,
    ) {
        let Some(state) = self.state_for_session(&session_id) else {
            return;
        };
        let incarnation = Arc::clone(&state.resync_incarnation);
        // ACP cannot launch a Goal and must still receive plan notices.
        let releases_launch_barrier =
            self.pane_kind == PaneKind::Chat && goal_command_starts_execution(&command);
        if releases_launch_barrier {
            *self
                .goal_launch_pending
                .entry(session_id.clone())
                .or_default() += 1;
        }
        let rpc = Arc::clone(&self.rpc);
        let tx = self.goal_completion_tx.clone();
        tokio::spawn(async move {
            let result = rpc
                .session_goal(&session_id, &command, expected_request_id.as_deref())
                .await
                .map_err(|error| GoalCommandFailure::from(&error));
            let _ = tx
                .send(GoalCompletion {
                    session_id,
                    incarnation,
                    releases_launch_barrier,
                    result,
                })
                .await;
        });
    }
}

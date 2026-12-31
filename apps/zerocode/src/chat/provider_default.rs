//! Agent defaults go through the existing supervised config writer. A saved
//! revision and a particular session's adoption are separate observations.
use super::{Chat, ChatPhase, ChatState, ModelPickerOverlay};
use crate::client::{RpcClient, SessionOverrides};
use crate::i18n::{t, t_args};
use crate::wire::{
    ConfigApplicationOutcome as Outcome, ConfigApplicationStatus,
    ConfigApplicationTarget as Target, PublishedConfigRevision as Revision,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub(super) struct Change {
    profile: String,
    /// This session chose its own provider after the save began.
    overridden: bool,
    updates: mpsc::Receiver<Update>,
}

// A saved value can have a validation warning independent of whether the
// focused session has installed it yet.
type Update = (Feedback, Option<String>);

#[derive(Debug, PartialEq)]
pub(super) enum Feedback {
    Pending,
    Applied(Option<String>),
    Saved,
    Rejected,
    Reload,
    Stale,
    Failed,
}

// Pin the first matching session generation. A daemon-wide reload request
// is compatible with a live change on the focused session.
fn outcome(
    status: &ConfigApplicationStatus,
    revision: &Revision,
    agent: &str,
    session: &str,
    generation: &mut Option<u64>,
) -> Option<Outcome> {
    if status.published_revision.epoch != revision.epoch
        || status.published_revision.sequence < revision.sequence
    {
        return None;
    }
    let mut selected = None;
    let mut daemon = None;
    for record in &status.records {
        if record.path != ["agents", agent, "model_provider"]
            || record.revision.epoch != revision.epoch
        {
            continue;
        }
        if record.revision.sequence > revision.sequence {
            return None;
        }
        if record.revision != *revision {
            continue;
        }
        match &record.target {
            Target::Session {
                id,
                generation: current,
            } if id == session => {
                if *generation.get_or_insert(*current) != *current {
                    return None;
                }
                selected = Some(record.outcome);
            }
            Target::Daemon if record.outcome == Outcome::QueuedForReload => {
                daemon = Some(record.outcome)
            }
            _ => {}
        }
    }
    if generation.is_some() {
        selected
    } else {
        daemon
    }
}

pub(super) async fn current_revision(rpc: &RpcClient) -> Option<Revision> {
    Some(
        rpc.config_status()
            .await
            .ok()?
            .application?
            .published_revision,
    )
}

pub(super) async fn publish(
    rpc: &RpcClient,
    agent: &str,
    session: &str,
    profile: &str,
    confirmed: Revision,
    updates: &mpsc::Sender<Update>,
) -> Update {
    // config/set has no compare-and-swap parameter. Recheck the version the
    // picker listed and never retry a write with an unknown result.
    if current_revision(rpc).await != Some(confirmed) || updates.is_closed() {
        return (Feedback::Stale, None);
    }
    let path = format!("agents.{agent}.model_provider");
    let Ok(saved) = rpc.config_set(&path, serde_json::json!(profile)).await else {
        return (Feedback::Failed, None);
    };
    let warning = saved.pre_existing_validation_error;
    let Some(revision) = saved.revision else {
        return (Feedback::Saved, warning);
    };
    let mut generation = None;
    for poll in 0..=60 {
        if poll > 0 {
            tokio::select! {
                () = updates.closed() => return (Feedback::Saved, warning),
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
        let Ok(Some(status)) = rpc.config_status().await.map(|s| s.application) else {
            return (Feedback::Saved, warning);
        };
        match outcome(&status, &revision, agent, session, &mut generation) {
            Some(Outcome::AppliedLive) => {
                return (
                    Feedback::Applied(Chat::configured_model(rpc, profile).await),
                    warning,
                );
            }
            Some(Outcome::Pending) => {
                if poll == 0
                    && updates
                        .send((Feedback::Pending, warning.clone()))
                        .await
                        .is_err()
                {
                    return (Feedback::Saved, warning);
                }
            }
            Some(Outcome::QueuedForReload) => return (Feedback::Reload, warning),
            Some(Outcome::Rejected) => return (Feedback::Rejected, warning),
            Some(Outcome::Unknown) | None => return (Feedback::Saved, warning),
        }
    }
    (Feedback::Saved, warning)
}

impl Chat {
    /// Called only after a successful terminal draw. Input sent before the
    /// confirmation was on screen, or before it moved, was aimed at something
    /// else, so discard it before Save can act.
    pub(crate) fn arm_provider_confirmation(
        &mut self,
        discard_buffered_input: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let ChatPhase::Active(state) = &mut self.phase else {
            return Ok(());
        };
        let drawn = state.provider_picker_drawn;
        if let ModelPickerOverlay::ConfirmDefault { armed, .. } = &mut state.model_picker
            && *armed != drawn
        {
            *armed = None;
            if drawn.is_some() {
                discard_buffered_input()?;
            }
            *armed = drawn;
        }
        Ok(())
    }
}

impl ChatState {
    pub(super) fn close_provider_picker(&mut self) {
        self.model_picker = ModelPickerOverlay::None;
        self.provider_picker_drawn = None;
        self.mark_dirty_full();
    }

    /// Record what the daemon accepted for this session. A provider chosen
    /// while a default is being saved is newer than that save's receipt.
    pub(super) fn set_session_overrides(&mut self, accepted: &SessionOverrides) {
        self.session_provider_override = accepted.model_provider.is_some();
        self.session_model_override = accepted.model.is_some();
        if let Some(change) = &mut self.default_change {
            change.overridden |= self.session_provider_override;
        }
    }

    pub(super) fn cancel_provider_confirmation(&mut self) {
        if matches!(self.model_picker, ModelPickerOverlay::ConfirmDefault { .. }) {
            self.close_provider_picker();
        }
    }

    pub(super) async fn confirm_provider_default(&mut self, rpc: &RpcClient) {
        if self.provider_picker_drawn.is_none() {
            return;
        }
        let ModelPickerOverlay::ConfiguredProviderStage(picker) = &self.model_picker else {
            return;
        };
        if self.default_change.is_some() {
            self.close_provider_picker();
            self.set_info_notice(t("zc-chat-provider-in-flight"));
            return;
        }
        // A default targets exactly one agents.<alias>.model_provider path.
        if self.agent_alias.is_empty()
            || self.agent_alias.contains('.')
            || self.agent_alias.chars().any(char::is_control)
            || picker.selected().is_none()
        {
            self.close_provider_picker();
            self.set_info_notice(t("zc-chat-provider-unavailable"));
            return;
        }
        // The environment wins over the file, so this default cannot be saved
        // here, and a daemon can report such a write as done. A restart starts
        // a new revision epoch, so the answer lasts as long as the revision.
        let path = format!("agents.{}.model_provider", self.agent_alias);
        let from_environment = rpc.config_list(Some(&path)).await.ok().map(|entries| {
            entries
                .iter()
                .any(|entry| entry.path == path && entry.is_env_overridden)
        });
        let revision = match (from_environment, self.provider_picker_revision.take()) {
            (Some(false), Some(revision)) => revision,
            (from_environment, _) => {
                self.close_provider_picker();
                self.set_info_notice(if from_environment == Some(true) {
                    t("zc-chat-provider-environment")
                } else {
                    t("zc-chat-provider-unavailable")
                });
                return;
            }
        };
        self.model_picker = ModelPickerOverlay::ConfirmDefault {
            picker: picker.clone(),
            revision,
            armed: None,
        };
        self.provider_picker_drawn = None;
        self.mark_dirty_full();
    }

    pub(super) fn save_provider_default(&mut self, rpc: &Arc<RpcClient>) {
        if self.default_change.is_some() {
            return;
        }
        let ModelPickerOverlay::ConfirmDefault {
            picker,
            revision,
            armed: Some(_),
        } = &self.model_picker
        else {
            return;
        };
        let Some(profile) = picker.selected().map(str::to_owned) else {
            return;
        };
        let revision = revision.clone();
        let agent = self.agent_alias.clone();
        let session = self.session_id.clone();
        let rpc = Arc::clone(rpc);
        let (tx, updates) = mpsc::channel(2);
        self.close_provider_picker();
        self.set_info_notice(t("zc-chat-provider-saving"));
        self.default_change = Some(Change {
            profile: profile.clone(),
            overridden: false,
            updates,
        });
        tokio::spawn(async move {
            let result = publish(&rpc, &agent, &session, &profile, revision, &tx).await;
            let _ = tx.send(result).await;
        });
    }

    pub(super) fn update_provider_feedback(&mut self, connected: bool) {
        if !connected {
            self.cancel_provider_confirmation();
            self.default_change = None;
            return;
        }
        let Some(change) = self.default_change.as_mut() else {
            return;
        };
        let (update, warning) = match change.updates.try_recv() {
            Ok(update) => update,
            Err(mpsc::error::TryRecvError::Empty) => return,
            Err(mpsc::error::TryRecvError::Disconnected) => (Feedback::Failed, None),
        };
        let profile = change.profile.clone();
        let overridden = change.overridden;
        if update != Feedback::Pending {
            self.default_change = None;
        }
        // The daemon switches only a session that follows its agent. An
        // override remembered from before the save is therefore gone: a failed
        // turn can rebuild the session without it.
        if matches!(update, Feedback::Applied(_)) && self.session_provider_override && !overridden {
            self.session_provider_override = false;
            self.session_model_override = false;
        }
        let label = match update {
            Feedback::Stale => t("zc-chat-provider-stale"),
            Feedback::Failed => t("zc-chat-provider-failed"),
            Feedback::Rejected => t("zc-chat-provider-rejected"),
            Feedback::Pending => t_args("zc-chat-provider-pending", &[("profile", &profile)]),
            _ if self.session_provider_override => t("zc-chat-provider-overridden"),
            Feedback::Reload => t("zc-chat-provider-reload"),
            Feedback::Saved => t_args("zc-chat-provider-saved", &[("profile", &profile)]),
            Feedback::Applied(model) => {
                let model = if self.session_model_override {
                    self.model.clone()
                } else {
                    model
                };
                self.set_model_identity(Some(&profile), model.as_deref());
                t_args("zc-chat-provider-applied", &[("profile", &profile)])
            }
        };
        let notice = match warning {
            Some(error) => t_args(
                "zc-chat-provider-with-warning",
                &[("status", &label), ("err", &error)],
            ),
            None => label,
        };
        self.set_info_notice(notice);
        self.mark_dirty_full();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ConfigApplicationRecord;

    #[test]
    fn exact_session_receipt_wins_over_daemon_reload_but_not_replacement() {
        let revision = Revision {
            epoch: "this".into(),
            sequence: 7,
        };
        let path = vec![
            "agents".to_owned(),
            "research".to_owned(),
            "model_provider".to_owned(),
        ];
        let mut status = ConfigApplicationStatus {
            published_revision: revision.clone(),
            record_limit: 12,
            truncated: false,
            records: vec![
                ConfigApplicationRecord {
                    revision: revision.clone(),
                    path: path.clone(),
                    target: Target::Daemon,
                    outcome: Outcome::QueuedForReload,
                    reason: None,
                },
                ConfigApplicationRecord {
                    revision: revision.clone(),
                    path,
                    target: Target::Session {
                        id: "current".into(),
                        generation: 42,
                    },
                    outcome: Outcome::Pending,
                    reason: None,
                },
            ],
        };
        let mut generation = None;
        let read = |s: &ConfigApplicationStatus, g: &mut Option<u64>| {
            outcome(s, &revision, "research", "current", g)
        };
        assert_eq!(read(&status, &mut generation), Some(Outcome::Pending));
        assert_eq!(generation, Some(42));
        status.records[1].outcome = Outcome::AppliedLive;
        status.published_revision.sequence += 1;
        assert_eq!(read(&status, &mut generation), Some(Outcome::AppliedLive));
        status.records[1].revision.sequence += 1;
        assert_eq!(read(&status, &mut generation), None);
        status.records[1].revision.sequence -= 1;
        status.records[1].path[1] = "unrelated".into();
        assert_eq!(read(&status, &mut generation), None);
        status.records[1].path[1] = "research".into();
        status.records[1].target = Target::Session {
            id: "current".into(),
            generation: 43,
        };
        assert_eq!(read(&status, &mut generation), None);
        status.records.pop();
        assert_eq!(read(&status, &mut generation), None);
        assert_eq!(read(&status, &mut None), Some(Outcome::QueuedForReload));
        status.published_revision.epoch = "later".into();
        assert_eq!(read(&status, &mut None), None);
    }
}

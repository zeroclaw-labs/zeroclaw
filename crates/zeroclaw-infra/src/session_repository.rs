//! Standard session repository used by protocol entrances. Event storage and
//! projections are shared; the protocol is metadata on a session, never part
//! of its identity.
use crate::session_events::{catalog::SessionCatalog, scoped::EventStorePool};
use anyhow::{Context, Result};
use chrono::Utc;
use std::path::{Path, PathBuf};
use zeroclaw_api::plan::PlanEntry;
use zeroclaw_log::{Action, EventOutcome};
mod models;
mod view;
pub use models::*;

impl zeroclaw_api::session_events::management::AgentSessionPort for SessionRepository {
    fn count_live(&self, agent: &str) -> Result<usize> {
        self.count_live_sessions_by_agent(agent)
    }
    fn list_by_agent(
        &self,
        agent: &str,
    ) -> Result<Vec<zeroclaw_api::session_events::catalog::Session>> {
        Ok(self
            .catalog()?
            .query()
            .indexed_summaries()?
            .into_iter()
            .map(|(_, session)| session)
            .filter(|session| session.owning_agent.as_deref() == Some(agent))
            .collect())
    }
    fn close_by_agent(&self, agent: &str) -> Result<usize> {
        self.delete_sessions_by_agent(agent)
    }
    fn rename_agent(&self, from: &str, to: &str) -> Result<usize> {
        self.rename_sessions_by_agent(from, to)
    }
}

pub struct SessionRepository {
    data_dir: PathBuf,
    stores: EventStorePool,
}

impl SessionRepository {
    /// Bind the installation's canonical session store. Creation protocol is
    /// supplied separately as metadata when a session is created.
    pub fn new(data_dir: &Path) -> Result<Self> {
        Ok(Self {
            data_dir: data_dir.into(),
            stores: Default::default(),
        })
    }

    /// Query and command capabilities share the standard installation catalog.
    /// No protocol-specific connection or metadata state is retained.
    pub fn catalog(&self) -> Result<SessionCatalog> {
        SessionCatalog::open(&self.data_dir, &self.stores)?
            .context("standard session storage has not been initialized")
    }

    /// Run a synchronous effect while the canonical catalog holds its owner
    /// read boundary. Metadata changes and backend cutover take the same lock.
    pub fn with_session_owner<R>(
        &self,
        session_id: &str,
        effect: impl FnOnce(Option<&str>) -> Result<R>,
    ) -> Result<R> {
        let view = self.view()?;
        let record = view.required(session_id)?;
        let owner: Option<String> = record
            .owner_principal_id
            .as_ref()
            .map(|owner| owner.0.clone());
        effect(owner.as_deref())
    }

    fn view(&self) -> Result<view::RepositoryView> {
        let catalog = self.catalog()?;
        Ok(view::RepositoryView(catalog))
    }
    pub fn create_session(
        &self,
        session_uuid: &str,
        creation_source: &str,
        agent_alias: &str,
        workspace_dir: &str,
        principal_id: Option<&str>,
    ) -> Result<i64> {
        self.create_session_with_interaction_surface(
            session_uuid,
            creation_source,
            agent_alias,
            workspace_dir,
            None,
            principal_id,
        )
    }

    pub fn create_session_with_interaction_surface(
        &self,
        session_uuid: &str,
        creation_source: &str,
        agent_alias: &str,
        workspace_dir: &str,
        interaction_surface: Option<&str>,
        principal_id: Option<&str>,
    ) -> Result<i64> {
        let native = self.view()?;

        native.create(
            session_uuid,
            creation_source,
            agent_alias,
            vec![
                ("workspace_dir", serde_json::json!(workspace_dir)),
                (
                    "interaction_surface",
                    serde_json::json!(interaction_surface),
                ),
                ("principal_id", serde_json::json!(principal_id)),
            ],
        )
    }

    pub fn delete_session_owned(
        &self,
        session_uuid: &str,
        owner_principal_id: &str,
    ) -> Result<bool> {
        self.delete_session_authorized(session_uuid, Some(owner_principal_id), |_| Ok(()))
    }

    /// Hold the installation's mutation boundary and the caller's live grant
    /// through the title change. Protocol adapters supply authority; storage
    /// only compares the canonical owner with the expected owner.
    pub fn rename_session_authorized<G>(
        &self,
        session_id: &str,
        title: &str,
        expected_owner: Option<&str>,
        authorize: impl FnOnce(Option<&str>) -> Result<G>,
    ) -> Result<bool> {
        let native = self.view()?;
        let Some(record) = native.record(session_id)? else {
            return Ok(false);
        };
        let owner = record
            .owner_principal_id
            .as_ref()
            .map(|owner| owner.0.as_str());
        let _authority = authorize(owner)?;
        if owner != expected_owner || record.closed {
            return Ok(false);
        }
        native
            .0
            .commands()
            .change(&record, vec![("title", serde_json::json!(title))])?;
        Ok(true)
    }

    /// Exact-owner deletion, including the unscoped owner. `None` never
    /// grants an unscoped entrance access to a principal-owned session.
    pub fn delete_session_authorized<G>(
        &self,
        session_id: &str,
        expected_owner: Option<&str>,
        authorize: impl FnOnce(Option<&str>) -> Result<G>,
    ) -> Result<bool> {
        let native = self.view()?;
        let Some(record) = native.record(session_id)? else {
            return Ok(false);
        };
        let owner = record
            .owner_principal_id
            .as_ref()
            .map(|owner| owner.0.as_str());
        let _authority = authorize(owner)?;
        if owner != expected_owner {
            return Ok(false);
        }
        native.0.commands().close(&record, "session_deleted")?;
        Ok(true)
    }

    // Distinguish a missing session from an existing unscoped session.
    pub fn session_principal(&self, session_uuid: &str) -> Result<Option<Option<String>>> {
        let native = self.view()?;

        Ok(native
            .record(session_uuid)?
            .map(|record| record.owner_principal_id.map(|owner| owner.0)))
    }

    pub fn session_owner_and_surface(
        &self,
        session_uuid: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        let native = self.view()?;

        native
            .record(session_uuid)?
            .map(|record| {
                Ok((
                    record
                        .owner_principal_id
                        .as_ref()
                        .map(|owner| owner.0.clone()),
                    view::RepositoryView::value(&record, "interaction_surface", None)?,
                ))
            })
            .transpose()
    }

    pub fn bind_interaction_surface_if_unset(
        &self,
        session_uuid: &str,
        interaction_surface: &str,
    ) -> Result<String> {
        self.bind_interaction_surface_if_unset_authorized(session_uuid, interaction_surface, |_| {
            Ok(())
        })
    }

    pub fn bind_interaction_surface_if_unset_authorized<G>(
        &self,
        session_uuid: &str,
        interaction_surface: &str,
        authorize: impl FnOnce(Option<&str>) -> Result<G>,
    ) -> Result<String> {
        let native = self.view()?;

        let record = native.required(session_uuid)?;
        let owner: Option<String> = record
            .owner_principal_id
            .as_ref()
            .map(|owner| owner.0.clone());
        let _authority = authorize(owner.as_deref())?;
        let surface: Option<String> =
            view::RepositoryView::value(&record, "interaction_surface", None)?;
        if let Some(surface) = surface {
            return Ok(surface);
        }
        native.0.commands().change(
            &record,
            vec![(
                "interaction_surface",
                serde_json::json!(interaction_surface),
            )],
        )?;
        Ok(interaction_surface.into())
    }

    pub fn load_session(&self, session_uuid: &str) -> Result<Option<SessionTranscript>> {
        let native = self.view()?;

        native
            .detail(session_uuid)?
            .map(|record| native.data(session_uuid, &record))
            .transpose()
    }

    pub fn load_session_for_agent(
        &self,
        session_uuid: &str,
        agent_alias: &str,
    ) -> Result<Option<SessionTranscript>> {
        let native = self.view()?;

        native
            .detail(session_uuid)?
            .filter(|record| record.owning_agent.as_deref() == Some(agent_alias))
            .map(|record| native.data(session_uuid, &record))
            .transpose()
    }

    pub fn classify_session_for_agent(
        &self,
        session_uuid: &str,
        agent_alias: &str,
    ) -> Result<SessionOwnership> {
        let native = self.view()?;

        Ok(match native.record(session_uuid)? {
            Some(record) if record.owning_agent.as_deref() == Some(agent_alias) => {
                SessionOwnership::Owned
            }
            Some(_) => SessionOwnership::Foreign,
            None => SessionOwnership::Missing,
        })
    }

    pub fn is_live_session_for_agent(&self, session_uuid: &str, agent_alias: &str) -> Result<bool> {
        let native = self.view()?;

        Ok(native.record(session_uuid)?.is_some_and(|record| {
            record.owning_agent.as_deref() == Some(agent_alias) && !record.closed
        }))
    }

    pub fn list_session_ids(&self) -> Result<Vec<String>> {
        let native = self.view()?;

        Ok(native.summaries()?.into_iter().map(|(id, _)| id).collect())
    }

    pub fn load_session_for_restore(&self, session_uuid: &str) -> Result<SessionRestore> {
        let native = self.view()?;

        Ok(match native.detail(session_uuid)? {
            None => SessionRestore::Missing,
            Some(record) if record.closed => SessionRestore::Killed,
            Some(record) => {
                SessionRestore::Restorable(Box::new(native.data(session_uuid, &record)?))
            }
        })
    }

    /// Distinguish foreign ownership from a missing or terminal session while
    /// holding the same catalog boundary used by metadata mutations.
    pub fn load_session_for_restore_owned(
        &self,
        session_id: &str,
        expected_owner: Option<&str>,
    ) -> Result<Option<SessionRestore>> {
        let native = self.view()?;
        let Some(record) = native.record(session_id)? else {
            return Ok(Some(SessionRestore::Missing));
        };
        if record
            .owner_principal_id
            .as_ref()
            .map(|owner| owner.0.as_str())
            != expected_owner
        {
            return Ok(None);
        }
        Ok(Some(if record.closed {
            SessionRestore::Killed
        } else {
            let detail = native
                .detail(session_id)?
                .context("session disappeared while holding the catalog boundary")?;
            SessionRestore::Restorable(Box::new(native.data(session_id, &detail)?))
        }))
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionListEntry>> {
        let native = self.view()?;

        native
            .summaries()?
            .into_iter()
            .filter(|(_, record)| !record.closed)
            .map(|(id, record)| view::RepositoryView::summary(id, record))
            .collect()
    }

    /// Return live summaries and their canonical titles for one exact owner.
    /// An unscoped owner is a filter, rather than an administrator wildcard.
    pub fn list_sessions_owned(
        &self,
        owner: Option<&str>,
    ) -> Result<Vec<(SessionListEntry, Option<String>)>> {
        let native = self.view()?;
        native
            .summaries()?
            .into_iter()
            .filter(|(_, record)| {
                !record.closed
                    && record
                        .owner_principal_id
                        .as_ref()
                        .map(|value| value.0.as_str())
                        == owner
            })
            .map(|(id, record)| {
                let title = view::RepositoryView::value(&record, "title", None)?;
                Ok((view::RepositoryView::summary(id, record)?, title))
            })
            .collect()
    }

    pub fn list_live_sessions_by_agent(&self, agent_alias: &str) -> Result<Vec<SessionListEntry>> {
        let native = self.view()?;

        native
            .summaries()?
            .into_iter()
            .filter(|(_, record)| {
                !record.closed && record.owning_agent.as_deref() == Some(agent_alias)
            })
            .map(|(id, record)| view::RepositoryView::summary(id, record))
            .collect()
    }

    pub fn contains_session(&self, session_uuid: &str) -> Result<bool> {
        let native = self.view()?;

        Ok(native.record(session_uuid)?.is_some())
    }

    pub fn set_latest_context_input_tokens(
        &self,
        session_uuid: &str,
        latest_context_input_tokens: u64,
    ) -> Result<()> {
        let native = self.view()?;

        native.change(
            session_uuid,
            vec![(
                "latest_context_input_tokens",
                serde_json::json!(latest_context_input_tokens),
            )],
        )
    }

    pub fn clear_latest_context_input_tokens(&self, session_uuid: &str) -> Result<()> {
        let native = self.view()?;

        native.change(
            session_uuid,
            vec![("latest_context_input_tokens", serde_json::json!(0))],
        )
    }

    pub fn persist_usage_snapshot(
        &self,
        session_uuid: &str,
        input_tokens: Option<u64>,
        accepted: bool,
    ) -> Result<()> {
        if !accepted {
            return Ok(());
        }
        match input_tokens {
            Some(v) => self.set_latest_context_input_tokens(session_uuid, v),
            None => self.clear_latest_context_input_tokens(session_uuid),
        }
    }

    pub fn set_plan(&self, session_uuid: &str, entries: &[PlanEntry]) -> Result<()> {
        let native = self.view()?;

        native.change(session_uuid, vec![("plan", serde_json::json!(entries))])
    }

    pub fn get_plan(&self, session_uuid: &str) -> Result<Vec<PlanEntry>> {
        let native = self.view()?;

        native
            .record(session_uuid)?
            .map(|record| view::RepositoryView::value(&record, "plan", vec![]))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub fn append_event(
        &self,
        session_uuid: &str,
        action: Action,
        outcome: EventOutcome,
        payload: Option<&str>,
    ) -> Result<()> {
        let native = self.view()?;

        native.change(session_uuid, vec![("protocol_observation", serde_json::json!({"action":action.as_str(),"outcome":outcome.as_str(),"payload":payload}))])
    }

    pub fn delete_session(&self, session_uuid: &str) -> Result<bool> {
        let native = self.view()?;

        native.delete(session_uuid, None)
    }

    pub fn count_live_sessions_by_agent(&self, agent_alias: &str) -> Result<usize> {
        let native = self.view()?;

        Ok(native
            .summaries()?
            .iter()
            .filter(|(_, record)| {
                !record.closed && record.owning_agent.as_deref() == Some(agent_alias)
            })
            .count())
    }

    pub fn list_sessions_by_agent(&self, agent_alias: &str) -> Result<Vec<SessionListEntry>> {
        let native = self.view()?;

        native
            .summaries()?
            .into_iter()
            .filter(|(_, record)| record.owning_agent.as_deref() == Some(agent_alias))
            .map(|(id, record)| view::RepositoryView::summary(id, record))
            .collect()
    }

    pub fn projected_message_count(&self, session_uuid: &str) -> Result<Option<usize>> {
        let native = self.view()?;

        Ok(native
            .record(session_uuid)?
            .map(|record| record.message_count))
    }

    pub fn delete_sessions_by_agent(&self, agent_alias: &str) -> Result<usize> {
        let native = self.view()?;

        let records = native.summaries()?;
        let mut changed = 0;
        for (_, record) in records
            .into_iter()
            .filter(|(_, record)| record.owning_agent.as_deref() == Some(agent_alias))
        {
            native.0.commands().close(&record, "session_deleted")?;
            changed += 1;
        }
        Ok(changed)
    }

    pub fn rename_sessions_by_agent(&self, from: &str, to: &str) -> Result<usize> {
        let native = self.view()?;

        let records = native.summaries()?;
        let mut changed = 0;
        for (_, record) in records
            .into_iter()
            .filter(|(_, record)| record.owning_agent.as_deref() == Some(from))
        {
            native
                .0
                .commands()
                .change(&record, vec![("owning_agent", serde_json::json!(to))])?;
            changed += 1;
        }
        Ok(changed)
    }

    pub fn mark_session_killed_atomic(&self, session_uuid: &str) -> Result<SessionKillTransition> {
        self.mark_session_killed_atomic_for_owner(session_uuid, None)
    }

    pub fn mark_session_killed_atomic_for_owner(
        &self,
        session_uuid: &str,
        owner_principal_id: Option<&str>,
    ) -> Result<SessionKillTransition> {
        self.mark_session_killed_atomic_for_owner_authorized(
            session_uuid,
            owner_principal_id,
            |_| Ok(()),
        )
    }

    pub fn mark_session_killed_atomic_for_owner_authorized<G>(
        &self,
        session_uuid: &str,
        owner_principal_id: Option<&str>,
        authorize: impl FnOnce(Option<&str>) -> Result<G>,
    ) -> Result<SessionKillTransition> {
        let native = self.view()?;
        let Some(record) = native.record(session_uuid)? else {
            return Ok(SessionKillTransition::Missing);
        };
        let owner: Option<String> = record
            .owner_principal_id
            .as_ref()
            .map(|owner| owner.0.clone());
        let _authority = authorize(owner.as_deref())?;
        // Preserve the host's administrative command: an absent owner filter
        // is allowed only after the caller's guard has inspected the actual
        // owner. This differs from exact-owner rename and deletion.
        native.kill(session_uuid, owner_principal_id)
    }

    pub fn mark_session_killed(&self, session_uuid: &str) -> Result<bool> {
        Ok(matches!(
            self.mark_session_killed_atomic(session_uuid)?,
            SessionKillTransition::Marked | SessionKillTransition::AlreadyKilled
        ))
    }

    pub fn is_session_killed(&self, session_uuid: &str) -> Result<bool> {
        let native = self.view()?;

        Ok(native
            .record(session_uuid)?
            .is_some_and(|record| record.closed))
    }

    pub fn touch_session(&self, session_uuid: &str) -> Result<()> {
        let native = self.view()?;

        if let Some(record) = native.record(session_uuid)? {
            native.0.commands().change(
                &record,
                vec![(
                    "last_activity",
                    serde_json::json!(Utc::now().timestamp_millis()),
                )],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_events::{installation::NativeBackend, upgrade::upgrade_installation};

    #[test]
    fn owner_scoped_commands_and_restore_preserve_the_current_master_boundary() {
        for backend in [NativeBackend::Sqlite, NativeBackend::Jsonl] {
            let directory = tempfile::tempdir().expect("directory");
            upgrade_installation(directory.path(), backend, |_| "agent".into()).expect("ready");
            let repository = SessionRepository::new(directory.path()).expect("repository");
            repository
                .create_session("owned", "rpc", "agent", "/workspace", Some("owner"))
                .unwrap();
            repository
                .create_session("unscoped", "cli", "agent", "/workspace", None)
                .unwrap();
            assert!(
                repository
                    .load_session_for_restore_owned("owned", None)
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                repository
                    .load_session_for_restore_owned("missing", None)
                    .unwrap(),
                Some(SessionRestore::Missing)
            ));
            assert!(matches!(
                repository
                    .load_session_for_restore_owned("owned", Some("owner"))
                    .unwrap(),
                Some(SessionRestore::Restorable(_))
            ));
            assert_eq!(repository.list_sessions_owned(None).unwrap().len(), 1);
            assert_eq!(
                repository.list_sessions_owned(Some("owner")).unwrap()[0]
                    .0
                    .session_uuid,
                "owned"
            );
            assert!(
                !repository
                    .rename_session_authorized("owned", "foreign title", None, |_| Ok(()))
                    .unwrap()
            );
            assert!(
                !repository
                    .delete_session_authorized("owned", None, |_| Ok(()))
                    .unwrap()
            );
            assert_eq!(
                repository
                    .mark_session_killed_atomic_for_owner_authorized(
                        "owned",
                        Some("another-owner"),
                        |_| Ok(())
                    )
                    .unwrap(),
                SessionKillTransition::Missing
            );
            assert!(
                repository
                    .rename_session_authorized(
                        "owned",
                        "refused title",
                        Some("owner"),
                        |_| -> Result<()> { anyhow::bail!("authority revoked") }
                    )
                    .is_err()
            );
            assert!(
                repository
                    .delete_session_authorized("owned", Some("owner"), |_| -> Result<()> {
                        anyhow::bail!("authority revoked")
                    })
                    .is_err()
            );
            assert!(
                repository
                    .rename_session_authorized("owned", "renamed", Some("owner"), |owner| {
                        assert_eq!(owner, Some("owner"));
                        Ok(())
                    })
                    .unwrap()
            );
            {
                let catalog = repository.catalog().unwrap();
                let stream =
                    zeroclaw_api::session_events::SessionStreamId::from_key("owned").unwrap();
                let record = catalog.query().summary(&stream).unwrap().unwrap();
                assert_eq!(record.field("title", String::new()).unwrap(), "renamed");
            }
            assert_eq!(
                repository.list_sessions_owned(Some("owner")).unwrap()[0].1,
                Some("renamed".into())
            );
            assert!(
                repository
                    .delete_session_authorized("owned", Some("owner"), |_| Ok(()))
                    .unwrap()
            );
            assert!(
                repository
                    .list_sessions_owned(Some("owner"))
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(
                repository
                    .load_session_for_restore_owned("unscoped", None)
                    .unwrap(),
                Some(SessionRestore::Restorable(_))
            ));
            repository
                .create_session("admin-kill", "rpc", "agent", "/workspace", Some("owner"))
                .unwrap();
            assert!(
                repository
                    .mark_session_killed_atomic_for_owner_authorized(
                        "admin-kill",
                        None,
                        |_| -> Result<()> { anyhow::bail!("authority revoked") }
                    )
                    .is_err()
            );
            assert_eq!(
                repository
                    .mark_session_killed_atomic_for_owner_authorized("admin-kill", None, |owner| {
                        assert_eq!(owner, Some("owner"));
                        Ok(())
                    })
                    .unwrap(),
                SessionKillTransition::Marked
            );
            assert!(matches!(
                repository
                    .load_session_for_restore_owned("admin-kill", Some("owner"))
                    .unwrap(),
                Some(SessionRestore::Killed)
            ));
        }
    }

    #[test]
    fn native_owner_effect_refusal_preserves_metadata_and_lifecycle() {
        for backend in [NativeBackend::Sqlite, NativeBackend::Jsonl] {
            let directory = tempfile::tempdir().expect("directory");
            upgrade_installation(directory.path(), backend, |_| "agent".into()).expect("ready");
            let repository = SessionRepository::new(directory.path()).expect("repository");
            repository
                .create_session("owned", "rpc", "agent", "/workspace", Some("owner"))
                .expect("session");
            assert!(
                repository
                    .bind_interaction_surface_if_unset_authorized(
                        "owned",
                        "code",
                        |owner| -> Result<()> {
                            assert_eq!(owner, Some("owner"));
                            anyhow::bail!("authority revoked")
                        }
                    )
                    .is_err()
            );
            assert!(
                repository
                    .mark_session_killed_atomic_for_owner_authorized(
                        "owned",
                        Some("owner"),
                        |owner| -> Result<()> {
                            assert_eq!(owner, Some("owner"));
                            anyhow::bail!("authority revoked")
                        }
                    )
                    .is_err()
            );
            assert!(
                repository
                    .with_session_owner("owned", |owner| -> Result<()> {
                        assert_eq!(owner, Some("owner"));
                        anyhow::bail!("disclosure refused")
                    })
                    .is_err()
            );
            assert_eq!(
                repository
                    .session_owner_and_surface("owned")
                    .expect("metadata"),
                Some((Some("owner".into()), None))
            );
            assert!(!repository.is_session_killed("owned").expect("lifecycle"));
            assert_eq!(
                repository
                    .bind_interaction_surface_if_unset_authorized("owned", "code", |_| Ok(()))
                    .expect("surface"),
                "code"
            );
            assert!(matches!(
                repository
                    .mark_session_killed_atomic_for_owner_authorized(
                        "owned",
                        Some("owner"),
                        |_| Ok(())
                    )
                    .expect("kill"),
                SessionKillTransition::Marked
            ));
        }
    }

    #[test]
    fn protocol_entries_share_one_canonical_session_without_changing_owner_or_creation_source() {
        for backend in [NativeBackend::Sqlite, NativeBackend::Jsonl] {
            let directory = tempfile::tempdir().expect("directory");
            upgrade_installation(directory.path(), backend, |_| "unattributed".into())
                .expect("ready");
            let acp = SessionRepository::new(directory.path()).expect("repository");
            let rpc = SessionRepository::new(directory.path()).expect("repository");
            acp.create_session("same", "acp", "agent", "/workspace", Some("owner"))
                .expect("create ACP");
            rpc.create_session("same", "rpc", "agent", "/workspace", Some("owner"))
                .expect("reopen through RPC");
            assert!(
                rpc.create_session("same", "rpc", "agent", "/workspace", Some("other"))
                    .is_err()
            );
            assert_eq!(acp.list_session_ids().expect("ACP list"), vec!["same"]);
            assert_eq!(rpc.list_session_ids().expect("RPC list"), vec!["same"]);
            let catalog = acp.catalog().expect("catalog");
            let id = zeroclaw_api::session_events::SessionStreamId::from_key("same").expect("id");
            let record = catalog
                .query()
                .summary(&id)
                .expect("summary")
                .expect("session");
            assert_eq!(record.stream(), &id);
            assert_eq!(record.creation_source(), Some("acp"));
            assert!(!directory.path().join("sessions/acp-sessions.db").exists());
        }
    }

    #[test]
    fn nested_copies_restore_frozen_history_and_inherit_ownership_and_index_preview() {
        use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage};
        use zeroclaw_api::session_events::*;
        for backend in [NativeBackend::Sqlite, NativeBackend::Jsonl] {
            let directory = tempfile::tempdir().expect("directory");
            let legacy =
                crate::session_events::upgrade::legacy_acp::LegacyAcpStore::new(directory.path())
                    .expect("legacy fixture");
            legacy
                .create_session("original", "agent", "/workspace", Some("owner"))
                .expect("source");
            let messages = vec![ConversationMessage::Chat(ChatMessage::user(
                "original input",
            ))];
            legacy.append_turn("original", &messages).expect("history");
            upgrade_installation(directory.path(), backend, |_| "agent".into()).expect("upgrade");
            let repository = SessionRepository::new(directory.path()).expect("repository");
            let catalog = repository.catalog().expect("catalog");
            let original = SessionStreamId::from_key("original").expect("id");
            let copied = SessionStreamId::from_key("copied").expect("id");
            for (target, source) in [("copied", &original), ("nested", &copied)] {
                let row = catalog
                    .query()
                    .summary(source)
                    .expect("summary")
                    .expect("source");
                catalog
                    .commands()
                    .create_copy(crate::session_events::catalog::SessionCopy {
                        session_id: &SessionId::from(target),
                        source: &context_read::CopySource {
                            cursor: row.head,
                            branch_id: BranchId::parse(format!("branch-{source}")).expect("branch"),
                        },
                        creation_source: "rpc",
                        owning_agent: "agent",
                    })
                    .expect("copy");
            }
            let body = PayloadRecord::json(
                "session.context/v1",
                &serde_json::json!({"message_refs":[]}),
            )
            .expect("later empty context");
            let mut context = SessionEvent::typed(
                original,
                EventData::ContextProjectionCreated {
                    source_ranges: vec![],
                    summary_ref: None,
                    budget: 0,
                    reason_key: "fixture_replacement".into(),
                    algorithm_version: "fixture/v1".into(),
                    result_ref: StoredPayloadRef::from(&body),
                    summary_source_refs: vec![],
                    transform_started_event_id: None,
                },
                EventActor::default(),
            )
            .expect("context");
            context.branch_id =
                Some(BranchId::parse(format!("branch-{original}")).expect("branch"));
            catalog
                .store()
                .append_batch(AppendRequest {
                    stream_id: original,
                    expected_head: catalog.store().head(&original).expect("head"),
                    idempotency_key: "later-source-context".into(),
                    events: vec![context],
                    payloads: vec![body],
                    erasure_reference_commitment: None,
                })
                .expect("later source write");
            drop(catalog);
            assert!(
                repository
                    .load_session("original")
                    .expect("source")
                    .expect("source exists")
                    .messages
                    .is_empty()
            );
            for id in ["copied", "nested"] {
                let copy = repository
                    .load_session(id)
                    .expect("load copy")
                    .expect("copy exists");
                assert_eq!(copy.principal_id.as_deref(), Some("owner"));
                assert_eq!(copy.workspace_dir, "/workspace");
                assert_eq!(
                    serde_json::to_value(copy.messages).expect("copy messages"),
                    serde_json::to_value(&messages).expect("original messages")
                );
            }
            let catalog = repository.catalog().expect("catalog");
            for row in catalog.query().index_records().expect("index") {
                assert_eq!(row.message_count, 1);
                assert_eq!(row.first_user_preview.as_deref(), Some("original input"));
            }
        }
    }
}

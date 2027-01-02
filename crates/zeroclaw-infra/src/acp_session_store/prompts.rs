//! ACP prompt attachments belong to the existing AUTOINCREMENT session row.
//! An admitted handle cannot follow a UUID through deletion and recreation.
use super::*;
use crate::session_backend::SessionPromptBudget;
use crate::session_prompts::{
    MAX_SESSION_PROMPTS, MAX_SESSION_PROMPTS_BYTES, SessionPrompt, SessionPromptSetOutcome,
    render_session_prompts, validate_prompt, validate_prompt_id,
};
use std::sync::Arc;

#[derive(Clone)]
pub struct AcpPromptBinding {
    store: Arc<AcpSessionStore>,
    session_uuid: String,
    row_id: i64,
    agent_alias: String,
    principal: Option<String>,
}

impl AcpSessionStore {
    /// Check authority under the same transaction that reads the collection.
    /// WebChat shares the database but is not a native ACP/Code surface.
    pub fn admit_prompt_snapshot<G>(
        self: &Arc<Self>,
        session_uuid: &str,
        agent_alias: &str,
        authorize: impl FnOnce(Option<&str>) -> Result<G>,
    ) -> Result<Option<(AcpPromptBinding, String)>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let (row_id, principal, surface): (i64, Option<String>, Option<String>) = tx.query_row(
            "SELECT id, principal_id, interaction_surface FROM acp_sessions
             WHERE session_uuid = ?1 AND agent_alias = ?2 AND killed_at IS NULL",
            params![session_uuid, agent_alias],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let _authority = authorize(principal.as_deref())?;
        if surface.as_deref() == Some("webchat") {
            return Ok(None);
        }
        let binding = AcpPromptBinding {
            store: Arc::clone(self),
            session_uuid: session_uuid.to_owned(),
            row_id,
            agent_alias: agent_alias.to_owned(),
            principal,
        };
        let rendered = render_session_prompts(&binding.read(&tx)?);
        Ok(Some((binding, rendered)))
    }
}

impl AcpPromptBinding {
    pub fn belongs_to(&self, key: &str) -> bool {
        self.session_uuid == key
    }

    async fn checked<T: Send + 'static>(
        &self,
        behavior: TransactionBehavior,
        effect: impl FnOnce(&Self, &Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // A dropped tool future cannot abort a running blocking task. Reject
        // a cancelled operation after lock contention and before commit.
        let cancelled = zeroclaw_api::tool::ToolExecutionContext::current()
            .and_then(|context| {
                context
                    .cancellation_token()
                    .map(|token| token.child_token())
            })
            .unwrap_or_default();
        let _cancel_on_drop = cancelled.clone().drop_guard();
        let binding = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = binding.store.conn.lock();
            anyhow::ensure!(!cancelled.is_cancelled(), "ACP prompt operation cancelled");
            let tx = conn.transaction_with_behavior(behavior)?;
            tx.query_row(
                "SELECT 1 FROM acp_sessions WHERE id = ?1 AND session_uuid = ?2
             AND agent_alias = ?3 AND principal_id IS ?4 AND killed_at IS NULL
             AND interaction_surface IS NOT 'webchat'",
                params![
                    binding.row_id,
                    binding.session_uuid,
                    binding.agent_alias,
                    binding.principal
                ],
                |_| Ok(()),
            )
            .context("ACP session prompt owner is no longer active")?;
            anyhow::ensure!(!cancelled.is_cancelled(), "ACP prompt operation cancelled");
            let result = effect(&binding, &tx)?;
            anyhow::ensure!(!cancelled.is_cancelled(), "ACP prompt operation cancelled");
            tx.commit()?;
            Ok(result)
        })
        .await?
    }

    fn read(&self, tx: &Transaction<'_>) -> Result<Vec<SessionPrompt>> {
        let mut stmt = tx.prepare(
            "SELECT prompt_id, content, updated_at FROM acp_session_prompts
             WHERE session_id = ?1 ORDER BY prompt_id",
        )?;
        let prompts = stmt
            .query_map([self.row_id], |row| {
                Ok(SessionPrompt {
                    id: row.get(0)?,
                    content: row.get(1)?,
                    updated_at: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        anyhow::ensure!(
            prompts.len() <= MAX_SESSION_PROMPTS,
            "session prompt limit reached"
        );
        for prompt in &prompts {
            let (id, _) = validate_prompt(&prompt.id, &prompt.content)?;
            anyhow::ensure!(id == prompt.id, "noncanonical session prompt ID");
        }
        Ok(prompts)
    }

    pub async fn list(&self) -> Result<Vec<SessionPrompt>> {
        self.checked(TransactionBehavior::Deferred, Self::read)
            .await
    }

    pub async fn set(
        &self,
        id: &str,
        content: &str,
        budget: Option<SessionPromptBudget>,
    ) -> Result<SessionPromptSetOutcome> {
        let (id, content) = validate_prompt(id, content)?;
        self.checked(TransactionBehavior::Immediate, move |binding, tx| {
            let mut proposed = binding.read(tx)?;
            let now = Utc::now().to_rfc3339();
            let outcome = match proposed.binary_search_by(|p| p.id.cmp(&id)) {
                Ok(index) => {
                    proposed[index].content.clone_from(&content);
                    SessionPromptSetOutcome::Updated
                }
                Err(index) => {
                    anyhow::ensure!(
                        proposed.len() < MAX_SESSION_PROMPTS,
                        "session prompt limit reached"
                    );
                    proposed.insert(
                        index,
                        SessionPrompt {
                            id: id.clone(),
                            content: content.clone(),
                            updated_at: now.clone(),
                        },
                    );
                    SessionPromptSetOutcome::Created
                }
            };
            anyhow::ensure!(
                proposed.iter().map(|p| p.content.len()).sum::<usize>()
                    <= MAX_SESSION_PROMPTS_BYTES,
                "session prompt aggregate limit reached"
            );
            anyhow::ensure!(
                budget.is_none_or(|b| b.permits(&render_session_prompts(&proposed))),
                "session prompt collection exceeds the current prompt budget"
            );
            tx.execute(
                "INSERT INTO acp_session_prompts (session_id, prompt_id, content, updated_at)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(session_id, prompt_id)
                 DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
                params![binding.row_id, id, content, now],
            )?;
            Ok(outcome)
        })
        .await
    }

    pub async fn delete(&self, id: &str) -> Result<bool> {
        let id = validate_prompt_id(id)?;
        self.checked(TransactionBehavior::Immediate, move |binding, tx| {
            Ok(tx.execute(
                "DELETE FROM acp_session_prompts WHERE session_id = ?1 AND prompt_id = ?2",
                params![binding.row_id, id],
            )? != 0)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_prompt_cancelled_blocking_mutation_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(dir.path()).unwrap());
        store.create_session("code", "agent", ".", None).unwrap();
        let (binding, _) = store
            .admit_prompt_snapshot("code", "agent", |_| Ok(()))
            .unwrap()
            .unwrap();
        binding.set("task", "original", None).await.unwrap();
        for signal_owner in [false, true] {
            let (started, wait) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let owner = tokio_util::sync::CancellationToken::new();
            let context = zeroclaw_api::tool::ToolExecutionContext::new(Some(owner.clone()));
            let mutation = binding.checked(TransactionBehavior::Immediate, move |binding, tx| {
                tx.execute(
                    "DELETE FROM acp_session_prompts WHERE session_id = ?1",
                    [binding.row_id],
                )?;
                started.send(()).unwrap();
                resume.recv_timeout(std::time::Duration::from_secs(5))?;
                Ok(())
            });
            let mut pending = Box::pin(context.run(mutation));
            tokio::select! {
                result = &mut pending => panic!("mutation finished before cancellation: {result:?}"),
                signal = wait => signal.unwrap(),
            }
            if signal_owner {
                // Keep the future alive without polling it again before commit.
                owner.cancel();
            } else {
                drop(pending);
                assert!(!owner.is_cancelled());
            }
            release.send(()).unwrap();
            assert_eq!(binding.list().await.unwrap()[0].content, "original");
        }
    }

    #[tokio::test]
    async fn session_prompt_snapshot_checks_owner_bounds_kill_and_row_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(AcpSessionStore::new(dir.path()).unwrap());
        store
            .create_session("code", "agent", ".", Some("owner"))
            .unwrap();
        assert!(
            store
                .admit_prompt_snapshot("code", "other", |_| Ok(()))
                .is_err()
        );
        assert!(
            store
                .admit_prompt_snapshot("code", "agent", |_| -> Result<()> {
                    anyhow::bail!("denied")
                })
                .is_err()
        );
        let (binding, snapshot) = store
            .admit_prompt_snapshot("code", "agent", |owner| {
                assert_eq!(owner, Some("owner"));
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert!(binding.set("Task", "bad", None).await.is_err());
        assert!(binding.set("task", &"é".repeat(1025), None).await.is_err());
        assert!(
            binding
                .set("task", "text", Some(SessionPromptBudget::new(100, 105)))
                .await
                .is_err()
        );
        assert!(binding.list().await.unwrap().is_empty());
        for id in ["z", "b", "a", "d"] {
            binding.set(id, "text", None).await.unwrap();
        }
        assert!(binding.set("fifth", "text", None).await.is_err());
        assert_eq!(
            binding.set(" a ", "new", None).await.unwrap(),
            SessionPromptSetOutcome::Updated
        );
        assert_eq!(binding.list().await.unwrap()[0].content, "new");
        assert!(snapshot.is_empty());
        let reopened = Arc::new(AcpSessionStore::new(dir.path()).unwrap());
        let (next, rendered) = reopened
            .admit_prompt_snapshot("code", "agent", |_| Ok(()))
            .unwrap()
            .unwrap();
        assert!(rendered.contains("new"));
        assert!(rendered.find("\"a\"").unwrap() < rendered.find("\"z\"").unwrap());
        assert!(next.delete("b").await.unwrap());
        assert!(!next.delete("b").await.unwrap());
        let count = || {
            store
                .conn
                .lock()
                .query_row("SELECT COUNT(*) FROM acp_session_prompts", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        store
            .mark_session_killed_atomic_for_owner("code", Some("owner"))
            .unwrap();
        assert_eq!(count(), 3);
        assert!(binding.list().await.is_err());
        assert!(
            store
                .admit_prompt_snapshot("code", "agent", |_| Ok(()))
                .is_err()
        );
        assert!(store.delete_session_owned("code", "owner").unwrap());
        assert_eq!(count(), 0);
        store
            .create_session("code", "agent", ".", Some("owner"))
            .unwrap();
        assert!(binding.set("a", "stale", None).await.is_err());
        assert!(next.delete("z").await.is_err());
        assert!(next.list().await.is_err());
        assert_eq!(count(), 0);
    }
}

//! Hindsight owns its pending work. The host provides authenticated turn
//! evidence, never a database handle or a transcript to reload.
use super::{
    client::Item,
    delivery::tick as process_queue,
    ledger::{Ledger, hash},
};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;
use zeroclaw_api::memory_traits::PrincipalScope;
use zeroclaw_config::live::LiveConfigHandle;

pub(super) const QUEUE: &str = "queue-v1";
tokio::task_local! { static TURN_PRINCIPAL: Option<zeroclaw_api::memory_traits::PrincipalScope>; }
/// Scope supplied by admitted channel execution, never by model tool arguments.
pub async fn scope_principal<T>(
    scope: Option<zeroclaw_api::memory_traits::PrincipalScope>,
    future: impl std::future::Future<Output = T>,
) -> T {
    TURN_PRINCIPAL.scope(scope, future).await
}

pub(super) fn admitted_scope() -> anyhow::Result<PrincipalScope> {
    TURN_PRINCIPAL
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .ok_or_else(|| anyhow::Error::msg("hindsight_principal_scope_required"))
}

/// Evidence from one successful turn, before prompt injection and display formatting.
pub struct CompletedTurn<'a> {
    pub turn: &'a str,
    pub user: &'a str,
    pub corrections: &'a [String],
    pub assistant: &'a str,
}

pub(super) fn check_principal(
    config: &zeroclaw_config::schema::Config,
    agent: &str,
    principal: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !principal.trim().is_empty()
            && config.agent(agent).is_some_and(|a| a.enabled
                && a.memory.backend == zeroclaw_config::multi_agent::MemoryBackendKind::Hindsight),
        "hindsight_source_agent_revoked"
    );
    if let Some(peer) = principal.strip_prefix("channel-peer:") {
        let (kind, alias, sender): (String, String, String) = serde_json::from_str(peer)?;
        let current = zeroclaw_config::hindsight::channel_principal(
            config, agent, &kind, &alias, &sender, false,
        )?;
        anyhow::ensure!(current == principal, "hindsight_channel_principal_revoked");
    }
    Ok(())
}

/// The conversation key groups compatible turns for batching. It is never
/// used for authorization or to open a session store.
pub async fn enqueue(
    live: &LiveConfigHandle,
    scope: &PrincipalScope,
    conversation: &str,
    evidence: CompletedTurn<'_>,
) -> anyhow::Result<()> {
    let CompletedTurn {
        turn,
        user,
        corrections,
        assistant,
    } = evidence;
    let agent = scope
        .agent_alias
        .as_deref()
        .ok_or_else(|| anyhow::Error::msg("hindsight_source_agent_missing"))?;
    let principal = &scope.principal_id;
    let (data, capacity, names) = {
        let config = live.read();
        if config.memory.backend != "hindsight" || !config.memory.hindsight.auto_retain {
            return Ok(());
        }
        config.validate_hindsight_memory()?;
        check_principal(&config, agent, principal)?;
        anyhow::ensure!(
            scope.namespace.is_none() && scope.tenant_id.is_none(),
            "hindsight_source_scope_unsupported"
        );
        (
            config.data_dir.clone(),
            config.memory.hindsight.queue_capacity,
            zeroclaw_config::speakers::resolve(&config, agent, principal)?,
        )
    };
    anyhow::ensure!(
        !turn.is_empty() && !conversation.is_empty() && !assistant.trim().is_empty(),
        "hindsight_invalid_turn"
    );
    let conversation = hash(conversation.as_bytes());
    let id = hash(&serde_json::to_vec(&(
        agent,
        principal,
        &conversation,
        QUEUE,
    ))?);
    let terminal = hash(&serde_json::to_vec(&(&id, turn))?);
    let timestamp = chrono::Utc::now().to_rfc3339();
    let mut messages: Vec<_> = std::iter::once(user)
            .chain(corrections.iter().map(String::as_str))
            .map(|text| serde_json::json!({"role":"user","speaker":names.user,"timestamp":timestamp,"content":super::eligible_content(text)}))
            .collect();
    messages.push(serde_json::json!({"role":"assistant","speaker":names.assistant,"timestamp":timestamp,"content":super::eligible_content(assistant)}));
    let content = serde_json::to_string(&messages)?;
    anyhow::ensure!(content.len() <= 128 * 1024, "hindsight_turn_too_large");
    let item = Item {
        content,
        document_id: format!("zeroclaw:conversation:{}", id),
        update_mode: Some("append".into()),
        timestamp,
        context: format!(
            "{} Timestamps are capture times.",
            super::source::conversation_context(&names)
        ),
        metadata: BTreeMap::new(),
    };

    let fingerprint = hash(&serde_json::to_vec(&(
        &terminal,
        user,
        corrections,
        assistant,
    ))?);
    let agent = agent.to_owned();
    let principal = principal.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let ledger = Ledger::open(&data)?;
        let mut db = ledger.queue_connection()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT fingerprint FROM queued_turns WHERE terminal=?1",
                [&terminal],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(previous) = previous {
            anyhow::ensure!(previous == fingerprint, "hindsight_turn_identity_conflict");
            return Ok(());
        }
        tx.execute(
            "INSERT OR IGNORE INTO streams(identity,agent,principal,session,branch,cursor)
             VALUES(?1,?2,?3,?4,?5,0)",
            params![id, agent, principal, conversation, QUEUE],
        )?;
        let sequence: u64 = tx.query_row(
            "SELECT cursor+1 FROM streams WHERE identity=?1",
            [&id],
            |r| r.get(0),
        )?;
        anyhow::ensure!(
            Ledger::advance_on(&tx, &id, sequence, Some(&terminal), capacity)?,
            "hindsight_outbox_full"
        );
        tx.execute(
            "INSERT INTO queued_turns(terminal,fingerprint,body) VALUES(?1,?2,?3)",
            params![terminal, fingerprint, serde_json::to_string(&item)?],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await?
}

pub struct Worker(tokio::task::AbortHandle);
impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn start(live: LiveConfigHandle) -> Worker {
    let task = zeroclaw_spawn::spawn!(async move {
        loop {
            if live.read().memory.backend == "hindsight" {
                let lease = (|| -> anyhow::Result<std::fs::File> {
                    Ledger::open(&live.read().data_dir)?;
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(live.read().data_dir.join("hindsight/ingestion.lock"))?;
                    file.try_lock()?;
                    Ok(file)
                })();
                match lease {
                    Ok(_lease) => {
                        let result = process_queue(&live).await;
                        if result.is_err() {
                            zeroclaw_log::record!(
                                WARN,
                                zeroclaw_log::Event::new(
                                    module_path!(),
                                    zeroclaw_log::Action::Note
                                ),
                                "hindsight_delivery_tick_failed"
                            );
                        }
                    }
                    Err(error) => {
                        if !matches!(
                            error.downcast_ref::<std::fs::TryLockError>(),
                            Some(std::fs::TryLockError::WouldBlock)
                        ) {
                            zeroclaw_log::record!(
                                WARN,
                                zeroclaw_log::Event::new(
                                    module_path!(),
                                    zeroclaw_log::Action::Note
                                ),
                                "hindsight_ingestion_lock_failed"
                            );
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });
    Worker(task.abort_handle())
}

#[cfg(test)]
mod tests {
    use super::super::delivery::recovery_tests::{FaultApi, config};
    use super::*;
    use zeroclaw_config::live::LiveConfig;

    #[tokio::test]
    async fn deferred_turn_survives_restart_without_session_storage() {
        let server = FaultApi::start();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path(), &server.url);
        cfg.channels.session_persistence = false;
        cfg.channels.session_backend = "jsonl".into();
        cfg.memory.hindsight.queue_capacity = 1;
        cfg.memory.hindsight.retention.deferred = true;
        let live = LiveConfig::new(cfg.clone());
        let scope = PrincipalScope::new("fixture-owner").with_agent(Some("fixture".into()));
        let capture = async |live: &LiveConfigHandle, turn: &str, assistant: &str| {
            enqueue(
                live,
                &scope,
                "fixture-chat",
                CompletedTurn {
                    turn,
                    user: "What time?",
                    corrections: &[],
                    assistant,
                },
            )
            .await
        };
        capture(&live.handle(), "a", "At noon").await.unwrap();
        capture(&live.handle(), "a", "At noon").await.unwrap();
        assert_eq!(
            capture(&live.handle(), "a", "Late")
                .await
                .unwrap_err()
                .to_string(),
            "hindsight_turn_identity_conflict"
        );
        assert_eq!(
            capture(&live.handle(), "b", "Later")
                .await
                .unwrap_err()
                .to_string(),
            "hindsight_outbox_full"
        );
        process_queue(&live.handle()).await.unwrap();
        assert_eq!(server.state.lock().unwrap().retain_posts, 0);
        drop(live);

        let ledger = Ledger::open(dir.path()).unwrap();
        assert_eq!(ledger.delivery_counts().unwrap()["pending"], 1);
        ledger
            .set_retention_control(&super::super::retention::Control::Draining {
                until: chrono::Utc::now().timestamp() + 60,
            })
            .unwrap();
        let restarted = LiveConfig::new(cfg);
        process_queue(&restarted.handle()).await.unwrap();
        server.state.lock().unwrap().status = "completed".into();
        ledger.retry_pending().unwrap();
        process_queue(&restarted.handle()).await.unwrap();
        capture(&restarted.handle(), "a", "At noon").await.unwrap();
        assert_eq!(server.state.lock().unwrap().retain_posts, 1);
        assert_eq!(ledger.delivery_counts().unwrap()["completed"], 1);
        assert_eq!(
            ledger
                .queue_connection()
                .unwrap()
                .query_row("SELECT count(body) FROM queued_turns", [], |r| r
                    .get::<_, usize>(0))
                .unwrap(),
            0
        );
        assert!(!dir.path().join("sessions").exists());
    }

    #[tokio::test]
    #[ignore = "requires an explicitly selected Hindsight service with a model-backed worker"]
    async fn real_deferred_turn_reaches_recall_after_restart() -> anyhow::Result<()> {
        // Other backends also run this crate's ignored tests in CI.
        if std::env::var_os("ZEROCLAW_TEST_HINDSIGHT_URL").is_none() {
            eprintln!("Skipping live Hindsight test without ZEROCLAW_TEST_HINDSIGHT_URL");
            return Ok(());
        }
        use super::super::{HindsightMemory, retention::Control};
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let mut cfg = config(dir.path(), &std::env::var("ZEROCLAW_TEST_HINDSIGHT_URL")?);
        cfg.channels.session_persistence = false;
        cfg.memory.hindsight.retention.deferred = true;
        let scope = PrincipalScope::new(format!("fixture-{}", uuid::Uuid::new_v4()))
            .with_agent(Some("fixture".into()));
        {
            let live = LiveConfig::new(cfg.clone());
            enqueue(
                &live.handle(),
                &scope,
                "fixture-chat",
                CompletedTurn {
                    turn: "turn-1",
                    user: "Our fictional rover is named Juniper.",
                    corrections: &["Juniper will explore the polar ice caps.".into()],
                    assistant: "I will remember that the polar exploration rover is named Juniper.",
                },
            )
            .await?;
            process_queue(&live.handle()).await?;
            let ledger = Ledger::open(dir.path())?;
            anyhow::ensure!(ledger.delivery_counts()?.get("pending") == Some(&1));
            anyhow::ensure!(
                ledger
                    .pending(1, true)?
                    .first()
                    .is_some_and(|turn| turn.operation.is_none())
            );
        }

        let live = LiveConfig::new(cfg.clone());
        let backend = HindsightMemory::new(
            &cfg.memory.hindsight,
            dir.path(),
            Some("fixture"),
            Some(live.handle()),
        )?;
        let bank = backend.bank(&scope)?;
        backend.client.ensure_bank(&bank).await?;
        let result = async {
            backend.ledger.set_retention_control(&Control::Draining {
                until: chrono::Utc::now().timestamp() + 300,
            })?;
            tokio::time::timeout(Duration::from_secs(300), async {
                loop {
                    process_queue(&live.handle()).await?;
                    let counts = backend.ledger.delivery_counts()?;
                    anyhow::ensure!(!counts.contains_key("failed"), "queued retain failed");
                    if counts.get("completed") == Some(&1) {
                        return anyhow::Ok(());
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            })
            .await??;
            let rows = backend
                .client
                .recall(&bank, "What is the polar rover named?", "mid", 512, false)
                .await?;
            anyhow::ensure!(
                rows.results
                    .iter()
                    .any(|fact| fact.text.to_lowercase().contains("juniper"))
            );
            anyhow::ensure!(!dir.path().join("sessions").exists());
            let retained: usize = backend.ledger.queue_connection()?.query_row(
                "SELECT count(body) FROM queued_turns",
                [],
                |r| r.get(0),
            )?;
            anyhow::ensure!(retained == 0);
            anyhow::Ok(())
        }
        .await;
        backend
            .client
            .request(
                reqwest::Method::DELETE,
                &["v1", "default", "banks", &bank],
                None,
                false,
            )
            .await?;
        result
    }
}

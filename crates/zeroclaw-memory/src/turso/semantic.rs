//! Exact hybrid search for the fresh-store preview with a local embedding provider.
use super::{COLUMNS, META, RecallScope, TursoMemory, entry, terms};
use crate::{
    MemoryConfig, MemoryEntry, ResolvedEmbeddingConfig,
    embeddings::{OpenAiEmbedding, query_embedding_text},
    vector,
};
use ::turso::{Connection, Value, params};
use anyhow::{Context, Result, ensure};
use std::{collections::HashMap, sync::Arc};
use zeroclaw_api::embedding::EmbeddingProvider;
use zeroclaw_config::schema::SearchMode;

pub(super) const ON_EDIT: &str = ", embedding=CASE WHEN shared.content=excluded.content THEN shared.embedding ELSE NULL END, text_revision=shared.text_revision+(shared.content<>excluded.content)";
const INIT: &str = "ALTER TABLE shared ADD COLUMN embedding BLOB;
ALTER TABLE shared ADD COLUMN text_revision INTEGER NOT NULL DEFAULT 0;
CREATE TABLE embedding_identity (singleton INTEGER PRIMARY KEY CHECK(singleton=1), endpoint TEXT NOT NULL, model TEXT NOT NULL, dimensions INTEGER NOT NULL);
UPDATE store_version SET version=2;";
const REPAIR_PAGE: i64 = 32;
const MAX_CONSECUTIVE_FAILURES: usize = 3;

pub(crate) struct Search {
    provider: Arc<dyn EmbeddingProvider>,
    endpoint: String,
    model: String,
    query_prefix: Option<String>,
    mode: SearchMode,
    vector_weight: f32,
    keyword_weight: f32,
}

fn validate_config(config: &MemoryConfig, r: &ResolvedEmbeddingConfig) -> Result<()> {
    if r.model_provider == "none" {
        ensure!(
            config.search_mode != SearchMode::Embedding,
            "embedding search requires a local embedding provider"
        );
        return Ok(());
    }
    let url = r
        .model_provider
        .strip_prefix("custom:")
        .and_then(|s| reqwest::Url::parse(s).ok());
    ensure!(
        url.is_some_and(|u| u.scheme() == "http"
            && matches!(u.host_str(), Some("127.0.0.1" | "[::1]"))
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none())
            && !r.model.trim().is_empty()
            && r.dimensions > 0
            && i64::try_from(r.dimensions).is_ok()
            && config.search_mode != SearchMode::Bm25,
        "use keyword recall with memory.embedding_provider = \"none\", or hybrid/embedding with a credential-free custom:http://loopback endpoint, a nonempty model ID and a positive vector width representable by the store"
    );
    Ok(())
}

impl Search {
    pub(crate) fn from_config(
        config: &MemoryConfig,
        r: &ResolvedEmbeddingConfig,
    ) -> Result<Option<Self>> {
        validate_config(config, r)?;
        let Some(url) = r.model_provider.strip_prefix("custom:") else {
            return Ok(None);
        };
        let endpoint = url.trim_end_matches('/').to_owned();
        // This preview needs no credential; never forward an inherited LLM key.
        let provider = Arc::new(OpenAiEmbedding::direct_local(
            &endpoint,
            &r.model,
            r.dimensions,
        )?);
        Ok(Some(Self {
            provider,
            endpoint,
            model: r.model.clone(),
            query_prefix: config.embedding_query_prefix.clone(),
            mode: config.search_mode,
            vector_weight: config.vector_weight as f32,
            keyword_weight: config.keyword_weight as f32,
        }))
    }
    pub(super) async fn initialize(&self, c: &Connection) -> Result<()> {
        c.execute_batch(INIT).await?;
        c.execute(
            "INSERT INTO embedding_identity VALUES(1,?,?,?)",
            params![
                self.endpoint.as_str(),
                self.model.as_str(),
                i64::try_from(self.provider.dimensions())?
            ],
        )
        .await?;
        Ok(())
    }
    pub(super) async fn verify_identity(&self, c: &Connection) -> Result<()> {
        let sql = "SELECT count(*) FROM embedding_identity WHERE singleton=1 AND endpoint=? AND model=? AND dimensions=?";
        let matches: i64 = c
            .prepare(sql)
            .await?
            .query_row(params![
                self.endpoint.as_str(),
                self.model.as_str(),
                i64::try_from(self.provider.dimensions())?
            ])
            .await?
            .get(0)?;
        ensure!(
            matches == 1,
            "stored Turso embedding identity differs; use the original configuration or a fresh store"
        );
        Ok(())
    }
    pub(super) async fn pending(
        &self,
        c: &Connection,
        owner: &str,
        key: &str,
    ) -> Result<Option<(String, i64)>> {
        let sql = "SELECT id,text_revision FROM shared WHERE agent=? AND key=? AND superseded_by IS NULL AND embedding IS NULL";
        let mut rows = c.query(sql, [owner, key]).await?;
        Ok(match rows.next().await? {
            Some(r) => Some((r.get(0)?, r.get(1)?)),
            None => None,
        })
    }
    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let v = self.provider.embed_one(text).await?;
        ensure!(
            v.len() == self.provider.dimensions() && v.iter().all(|x| x.is_finite()),
            "invalid embedding vector: wrong dimensions or non-finite value"
        );
        Ok(v)
    }
    pub(super) async fn embed_committed(
        &self,
        m: &TursoMemory,
        id: &str,
        rev: i64,
        text: &str,
    ) -> Result<()> {
        // No DB snapshot or writer held during inference. An unavailable model
        // never rolls back already acknowledged text or reuses a stale vector.
        let Ok(v) = self.embed(text).await else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "Turso text committed without an embedding; resubmit the note or run offline memory reindex"
            );
            return Ok(());
        };
        Self::attach(m, id, rev, &v).await?;
        Ok(())
    }

    async fn attach(m: &TursoMemory, id: &str, rev: i64, v: &[f32]) -> Result<bool> {
        let changed = m.connection().await?.execute(
            "UPDATE shared SET embedding=? WHERE id=? AND text_revision=? AND superseded_by IS NULL AND embedding IS NULL",
            params![vector::vec_to_bytes(v), id, rev],
        ).await.context("text committed; attaching Turso embedding")?;
        Ok(changed == 1)
    }

    pub(super) async fn repair_missing(&self, m: &TursoMemory) -> Result<usize> {
        let high: i64 = {
            let c = m.connection().await?;
            self.verify_identity(&c).await?;
            c.prepare("SELECT coalesce(max(rowid),0) FROM shared")
                .await?
                .query_row(())
                .await?
                .get(0)?
        };
        let mut after = 0;
        let mut filled = 0;
        let mut failed = 0usize;
        let mut consecutive_failures = 0;
        'scan: while after < high {
            let page = {
                let c = m.connection().await?;
                let mut rows = c.query(
                    "SELECT rowid,id,text_revision,content FROM shared WHERE rowid>? AND rowid<=? AND superseded_by IS NULL AND embedding IS NULL ORDER BY rowid LIMIT ?",
                    [after, high, REPAIR_PAGE],
                ).await?;
                let mut page = Vec::new();
                while let Some(row) = rows.next().await? {
                    page.push((
                        row.get::<i64>(0)?,
                        row.get::<String>(1)?,
                        row.get::<i64>(2)?,
                        row.get::<String>(3)?,
                    ));
                }
                page
            }; // release the cursor and connection before waiting on the model
            if page.is_empty() {
                break;
            }
            for (rowid, id, rev, text) in page {
                after = rowid;
                match self.embed(&text).await {
                    Ok(v) => {
                        consecutive_failures = 0;
                        filled += usize::from(Self::attach(m, &id, rev, &v).await?);
                    }
                    // Don't expose response bodies (which may echo note text) to the CLI.
                    Err(_) => {
                        failed += 1;
                        consecutive_failures += 1;
                        if consecutive_failures == MAX_CONSECUTIVE_FAILURES {
                            break 'scan;
                        }
                    }
                }
            }
        }
        ensure!(
            failed == 0,
            "Turso embedding repair incomplete: {filled} attached; inference failures: {failed}. Check the local model and rerun memory reindex."
        );
        Ok(filled)
    }

    pub(super) async fn recall(
        &self,
        m: &TursoMemory,
        scope: &RecallScope<'_>,
        q: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>> {
        let mut c = m.connection().await?; // verify store/identity before invoking inference
        let embedding_text = query_embedding_text(self.query_prefix.as_deref(), q);
        let query = match self.embed(&embedding_text).await {
            Ok(v) => Some(v),
            Err(_) if self.mode == SearchMode::Hybrid => None,
            Err(err) => return Err(err),
        };
        // One read snapshot: scores, visibility, and returned text agree even during edits.
        let tx = c.transaction().await?;
        let mut vs = Vec::new();
        let mut ks = Vec::new();
        let vector_live = query.is_some();
        if let Some(qv) = query {
            let mut sql = "SELECT id,embedding FROM shared WHERE superseded_by IS NULL AND embedding IS NOT NULL".to_owned();
            let mut args = vec![];
            scope.append(&mut sql, &mut args, vector_live);
            let mut rows = tx.query(sql, args).await?;
            while let Some(r) = rows.next().await? {
                let b = r.get::<Vec<u8>>(1)?;
                ensure!(
                    qv.len().checked_mul(4) == Some(b.len()),
                    "bad stored vector length"
                );
                let v = vector::bytes_to_vec(&b);
                ensure!(v.iter().all(|x| x.is_finite()), "non-finite stored vector");
                let score = vector::cosine_similarity(&qv, &v);
                if score > 0.0 {
                    vs.push((r.get::<String>(0)?, score));
                }
            }
        }
        if self.mode == SearchMode::Hybrid {
            let mut sql = "SELECT id,fts_score(key,content,?1) FROM shared WHERE fts_match(key,content,?1) AND superseded_by IS NULL".to_owned();
            let mut args = vec![terms(q).into()];
            scope.append(&mut sql, &mut args, vector_live);
            let mut rows = tx.query(sql, args).await?;
            while let Some(r) = rows.next().await? {
                // Hybrid ranking consumes f32 scores, as in the SQLite backend.
                let score = r.get::<f64>(1)? as f32;
                ks.push((r.get::<String>(0)?, score));
            }
        }
        let mut hits = if vs.is_empty() {
            crate::normalize::bm25_to_unit(&ks)
        } else if ks.is_empty() {
            vs
        } else {
            vector::hybrid_merge(&vs, &ks, self.vector_weight, self.keyword_weight, limit)
                .into_iter()
                .map(|r| (r.id, r.final_score))
                .collect()
        };
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(limit);
        let mut entries = HashMap::new();
        for batch in hits.chunks(128) {
            let slots = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT {COLUMNS},NULL,superseded_by,{META} FROM shared WHERE id IN ({slots})"
            );
            let mut rows = tx
                .query(
                    sql,
                    batch
                        .iter()
                        .map(|(id, _)| Value::from(id.as_str()))
                        .collect::<Vec<_>>(),
                )
                .await?;
            while let Some(r) = rows.next().await? {
                let e = entry(r, None)?;
                entries.insert(e.id.clone(), e);
            }
        }
        tx.commit().await?;
        hits.into_iter()
            .map(|(id, score)| {
                let mut e = entries
                    .remove(&id)
                    .context("scored entry missing from read snapshot")?;
                e.score = Some(f64::from(score));
                Ok(e)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Memory, MemoryCategory::Core, traits::PrincipalScope};
    use std::path::Path;
    use zeroclaw_config::schema::TursoJournalMode;
    struct Fixture;
    #[async_trait::async_trait]
    impl EmbeddingProvider for Fixture {
        fn name(&self) -> &str {
            "fixture"
        }
        fn dimensions(&self) -> usize {
            2
        }
        async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            texts
                .iter()
                .map(|t| match *t {
                    "mariner" | "mariner mariner mariner" => Ok(vec![1., 0.]),
                    "pilot vessel" => Ok(vec![0.8, 0.2]),
                    "pressed flowers" | "mariner among the pressed flowers" => Ok(vec![0., 1.]),
                    "outage" => anyhow::bail!("fixture outage"),
                    _ => panic!("unexpected inference; private or unrelated note?"),
                })
                .collect()
        }
    }
    fn db(path: &Path) -> TursoMemory {
        db_with_journal(path, TursoJournalMode::Mvcc)
    }
    fn db_with_journal(path: &Path, journal: TursoJournalMode) -> TursoMemory {
        let mut m = TursoMemory::new(path, journal);
        m.search = Some(Search {
            provider: Arc::new(Fixture),
            endpoint: "fixture".into(),
            model: "fixture-model".into(),
            query_prefix: None,
            mode: SearchMode::Hybrid,
            vector_weight: 0.7,
            keyword_weight: 0.3,
        });
        m
    }
    #[tokio::test]
    async fn time_bounded_recall_compares_rfc3339_instants() -> Result<()> {
        use crate::ExportFilter;

        // Same instants as the SQLite regression: two inclusive endpoints,
        // an interior hit, and two decoys that sort inside the window as text.
        let rows = [
            ("a", "2026-09-26T12:00:00+08:00"),
            ("b", "2026-09-26T04:30:00.123456789+00:00"),
            ("c", "2026-09-26T01:00:00-04:00"),
            ("d", "2026-09-26T04:30:00+08:00"),
            ("e", "2026-09-26T05:00:00.001Z"),
        ];
        let since = Some("2026-09-26T04:00:00Z");
        let until = Some("2026-09-26T05:00:00Z");
        let room = Some("room");
        let filter = ExportFilter {
            since: since.map(str::to_owned),
            until: until.map(str::to_owned),
            session_id: room.map(str::to_owned),
            ..Default::default()
        };
        let keys = |hits: Vec<MemoryEntry>| {
            let mut keys: Vec<_> = hits.into_iter().map(|e| e.key).collect();
            keys.sort_unstable();
            keys
        };
        for journal in [TursoJournalMode::Wal, TursoJournalMode::Mvcc] {
            for hybrid in [false, true] {
                let dir = tempfile::tempdir()?;
                let m = if hybrid {
                    db_with_journal(dir.path(), journal)
                } else {
                    TursoMemory::new(dir.path(), journal)
                };
                let scope = PrincipalScope::new("reader");
                let owner = m.ensure_agent_uuid("orchard").await?;
                let conn = m.connection().await?;
                for (key, timestamp) in rows {
                    m.store_with_agent(key, "mariner", Core, room, None, None, Some(&owner))
                        .await?;
                    m.store_for_principal(&scope, key, "mariner", Core, room)
                        .await?;
                    for table in ["shared", "private"] {
                        conn.execute(
                            format!("UPDATE {table} SET created_at=? WHERE key=?"),
                            [timestamp, key],
                        )
                        .await?;
                    }
                }
                for q in ["*", "mariner"] {
                    let hits = m
                        .recall_for_agents(&[&owner], q, 10, room, since, until)
                        .await?;
                    assert_eq!(
                        keys(hits),
                        ["a", "b", "c"],
                        "{journal:?} hybrid={hybrid} {q}"
                    );
                    let private = m
                        .recall_for_principal(&scope, q, 10, room, since, until)
                        .await?;
                    assert_eq!(keys(private), ["a", "b", "c"]);
                    // The same instant in two offsets is a non-empty window, even at LIMIT 1.
                    let end = Some("2026-09-25T21:00:00-07:00");
                    let hit = m
                        .recall_for_agents(&[&owner], q, 1, room, since, end)
                        .await?;
                    assert_eq!(keys(hit), ["a"]);
                }
                assert_eq!(keys(m.export(&filter).await?), ["a", "b", "c"]);
                assert_eq!(
                    keys(m.export_for_principal(&scope, &filter).await?),
                    ["a", "b", "c"]
                );
                assert_eq!(
                    keys(m.recall("*", 10, None, since, None).await?),
                    ["a", "b", "c", "e"]
                );
                assert_eq!(
                    keys(m.recall("*", 10, None, None, until).await?),
                    ["a", "b", "c", "d"]
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn hybrid_grants_refill_past_denied_hits_for_each_search_source() -> Result<()> {
        use crate::{
            AgentMemoryGrant, AgentScopedMemory,
            MemoryCategory::{Conversation, Daily},
            SqliteMemory,
        };
        for mode in [
            None,
            Some(TursoJournalMode::Wal),
            Some(TursoJournalMode::Mvcc),
        ] {
            let dir = tempfile::tempdir()?;
            let db: Arc<dyn Memory> = match mode {
                None => Arc::new(SqliteMemory::with_embedder(
                    "sqlite",
                    dir.path(),
                    Arc::new(Fixture),
                    0.7,
                    0.3,
                    32,
                    None,
                    SearchMode::Hybrid,
                )?),
                Some(journal) => Arc::new(db_with_journal(dir.path(), journal)),
            };
            let author = db.ensure_agent_uuid("author").await?;
            let reader = db.ensure_agent_uuid("reader").await?;
            let writer = AgentScopedMemory::new(db.clone(), &author, []);
            for i in 0..8 {
                writer
                    .store(&format!("denied{i}"), "mariner mariner mariner", Core, None)
                    .await?;
            }
            // Orthogonal to the query vector; the other note has no matching word.
            writer
                .store("word", "mariner among the pressed flowers", Daily, None)
                .await?;
            writer
                .store("meaning", "pilot vessel", Conversation, None)
                .await?;
            let ranked = writer.recall("mariner", 10, None, None, None).await?;
            assert_eq!(ranked.len(), 10, "{mode:?}");
            assert!(
                ranked[..8].iter().all(|hit| hit.category == Core),
                "{mode:?}"
            );
            for (category, expected) in [(Daily, "word"), (Conversation, "meaning")] {
                let view = AgentScopedMemory::new_with_grants(
                    db.clone(),
                    &reader,
                    [AgentMemoryGrant {
                        agent_id: author.clone(),
                        categories: Some([category.to_string()].into()),
                    }],
                );
                let hits = view.recall("mariner", 1, None, None, None).await?;
                assert_eq!(hits.len(), 1, "{mode:?}, {category}");
                assert_eq!(hits[0].key, expected, "{mode:?}, {category}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn retired_keys_reject_writes_without_losing_history() -> Result<()> {
        for journal in [TursoJournalMode::Wal, TursoJournalMode::Mvcc] {
            for hybrid in [false, true] {
                let dir = tempfile::tempdir()?;
                let open = || {
                    if hybrid {
                        db_with_journal(dir.path(), journal)
                    } else {
                        TursoMemory::new(dir.path(), journal)
                    }
                };
                let m = open();
                m.store("old", "pilot vessel", Core, None).await?;
                m.store("new", "pressed flowers", Core, None).await?;
                let old = m.get("old").await?.unwrap();
                let new = m.get("new").await?.unwrap();
                m.supersede(std::slice::from_ref(&old.id), &new.id).await?;
                let err = m.store("old", "violet", Core, None).await.unwrap_err();
                assert!(err.to_string().contains("superseded"));
                assert_eq!(m.get("old").await?.unwrap().content, old.content);
                drop(m);

                let reopened = open();
                let history = reopened.get("old").await?.unwrap();
                assert_eq!(history.id, old.id);
                assert_eq!(history.content, old.content);
                assert_eq!(history.superseded_by.as_deref(), Some(new.id.as_str()));
                let hits = reopened.recall("*", 10, None, None, None).await?;
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].id, new.id);
                assert!(
                    reopened
                        .recall("mariner", 10, None, None, None)
                        .await?
                        .is_empty()
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn session_recall_admits_durable_rows_only_with_a_query_vector() -> Result<()> {
        use crate::MemoryCategory::{Conversation, Custom, Daily};
        let dir = tempfile::tempdir()?;
        let m = db(dir.path());
        let owner = m.ensure_agent_uuid("orchard").await?;
        let neighbor = m.ensure_agent_uuid("harbor").await?;
        for (key, text, category, session, who) in [
            ("fact", "pilot vessel", Core, None, &owner),
            // Orthogonal vector: only the live hybrid keyword arm can return this daily note.
            ("mariner", "pressed flowers", Daily, None, &owner),
            ("outage", "pressed flowers", Core, None, &owner),
            ("local", "pilot vessel", Conversation, Some("here"), &owner),
            ("bound", "mariner", Core, Some("elsewhere"), &owner),
            ("unbound", "mariner", Conversation, None, &owner),
            (
                "other-category",
                "mariner",
                Custom("lab".into()),
                None,
                &owner,
            ),
            ("foreign", "mariner", Core, None, &neighbor),
        ] {
            m.store_with_agent(key, text, category, session, None, None, Some(who))
                .await?;
        }
        drop(m);
        let m = db(dir.path());
        for (query, session, expected) in [
            ("mariner", "here", vec!["fact", "local", "mariner"]),
            ("mariner", "fresh", vec!["fact", "mariner"]),
            ("*", "here", vec!["local"]),
            // The fixture rejects this query during inference. Its exact global key must not leak into keyword fallback.
            ("outage", "fresh", vec![]),
        ] {
            let hits = m
                .recall_for_agents(&[&owner], query, 20, Some(session), None, None)
                .await?;
            let mut keys: Vec<_> = hits.iter().map(|e| e.key.as_str()).collect();
            keys.sort_unstable();
            assert_eq!(keys, expected, "query {query}, session {session}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn semantic_reopen_filters_owner_and_rejects_old_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let m = db(dir.path());
        let owner = m.ensure_agent_uuid("orchard").await?;
        let neighbor = m.ensure_agent_uuid("harbor").await?;
        for (who, text) in [(&owner, "pilot vessel"), (&neighbor, "mariner")] {
            m.store_with_agent("n", text, Core, Some("room"), None, None, Some(who))
                .await?;
        }
        m.store_for_principal(
            &PrincipalScope::new("private"),
            "n",
            "never embed this",
            Core,
            None,
        )
        .await?;
        let id = m.get_for_agent("n", &owner).await?.unwrap().id;
        drop(m);
        let m = db(dir.path());
        let hit = m
            .recall_for_agents(&[&owner], "mariner", 1, Some("room"), None, None)
            .await?;
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].id, id);
        assert!(
            m.recall_for_agents(&[&owner], "mariner", 1, Some("other"), None, None)
                .await?
                .is_empty()
        );
        m.store_with_agent(
            "n",
            "pressed flowers",
            Core,
            Some("room"),
            None,
            None,
            Some(&owner),
        )
        .await?;
        // Leave the current revision unembedded: only the revision check (not
        // the IS NULL guard) can now stop the earlier inference from attaching.
        m.connection()
            .await?
            .execute("UPDATE shared SET embedding=NULL WHERE id=?", [id.as_str()])
            .await?;
        m.search
            .as_ref()
            .unwrap()
            .embed_committed(&m, &id, 0, "pilot vessel")
            .await?;
        let missing: i64 = m
            .connection()
            .await?
            .prepare("SELECT count(*) FROM shared WHERE id=? AND embedding IS NULL")
            .await?
            .query_row([id.as_str()])
            .await?
            .get(0)?;
        assert_eq!(missing, 1);
        m.store_with_agent(
            "n",
            "pressed flowers",
            Core,
            Some("room"),
            None,
            None,
            Some(&owner),
        )
        .await?;
        assert!(
            m.recall_for_agents(&[&owner], "mariner", 1, None, None, None)
                .await?
                .is_empty()
        );
        assert_eq!(
            m.recall_for_agents(&[&owner], "pressed flowers", 1, None, None, None)
                .await?[0]
                .id,
            id
        );
        // A failed document request clears the previous vector but not the text or ID.
        m.store_with_agent("n", "outage", Core, None, None, None, Some(&owner))
            .await?;
        assert_eq!(
            m.recall_for_agents(&[&owner], "outage", 1, None, None, None)
                .await?[0]
                .id,
            id
        );
        assert!(
            m.recall_for_agents(&[&owner], "pressed flowers", 1, None, None, None)
                .await?
                .is_empty()
        );
        Ok(())
    }
    #[tokio::test]
    async fn incompatible_preview_modes_and_identities_do_not_adopt_the_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let lexical = TursoMemory::new(dir.path(), TursoJournalMode::Mvcc);
            lexical.count().await?;
        }
        assert!(db(dir.path()).count().await.is_err());
        let dir = tempfile::tempdir()?;
        {
            let semantic = db(dir.path());
            semantic.store("n", "pilot vessel", Core, None).await?;
        }
        assert!(
            TursoMemory::new(dir.path(), TursoJournalMode::Mvcc)
                .count()
                .await
                .is_err()
        );
        let mut wrong = db(dir.path());
        wrong.search.as_mut().unwrap().endpoint = "different".into();
        assert!(wrong.count().await.is_err());
        assert_eq!(
            db(dir.path())
                .recall("mariner", 1, None, None, None)
                .await?[0]
                .key,
            "n"
        );
        Ok(())
    }
    #[tokio::test]
    async fn repair_pages_skip_private_and_obsolete_and_report_partial_progress() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let m = db(dir.path());
        m.store("bad", "outage", Core, None).await?;
        for i in 0..=REPAIR_PAGE {
            m.store(&format!("n{i}"), "pilot vessel", Core, None)
                .await?;
        }
        m.store_for_principal(
            &PrincipalScope::new("private"),
            "n",
            "never embed this",
            Core,
            None,
        )
        .await?;
        let c = m.connection().await?;
        c.execute("UPDATE shared SET embedding=NULL", ()).await?;
        c.execute("UPDATE shared SET superseded_by=(SELECT id FROM shared WHERE key='n0'), content='never embed this' WHERE key='n1'", ()).await?;
        let err = m.reindex().await.unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("{REPAIR_PAGE} attached; inference failures: 1"))
        );
        assert!(m.forget("bad").await?);
        assert_eq!(m.reindex().await?, 0);
        let embedded: i64 = c
            .prepare("SELECT count(embedding) FROM shared")
            .await?
            .query_row(())
            .await?
            .get(0)?;
        assert_eq!(embedded, REPAIR_PAGE);
        c.execute("UPDATE embedding_identity SET model='different'", ())
            .await?;
        assert!(
            m.reindex()
                .await
                .unwrap_err()
                .to_string()
                .contains("identity differs")
        );
        Ok(())
    }

    struct Paused {
        asked: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    }
    #[async_trait::async_trait]
    impl EmbeddingProvider for Paused {
        fn name(&self) -> &str {
            "paused"
        }
        fn dimensions(&self) -> usize {
            2
        }
        async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            if texts == ["pilot vessel"] {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.asked
                    .send(tx)
                    .map_err(|_| anyhow::Error::msg("listener gone"))?;
                rx.await?;
            }
            Fixture.embed(texts).await
        }
    }
    #[tokio::test]
    async fn late_store_embedding_cannot_attach_to_the_same_text_again() -> Result<()> {
        use tokio::time::{Duration, timeout};
        for journal in [TursoJournalMode::Wal, TursoJournalMode::Mvcc] {
            for recreate in [false, true] {
                let dir = tempfile::tempdir()?;
                let mut m = db_with_journal(dir.path(), journal);
                let (asked, mut seen) = tokio::sync::mpsc::unbounded_channel();
                m.search.as_mut().unwrap().provider = Arc::new(Paused { asked });
                let id = timeout(Duration::from_secs(10), async {
                    let first = m.store("note", "pilot vessel", Core, None);
                    tokio::pin!(first);
                    let old = tokio::select! {
                        res = &mut first => panic!("first inference ended early: {res:?}"),
                        gate = seen.recv() => gate.unwrap(),
                    };
                    let original = m.get("note").await?.unwrap().id;
                    if recreate {
                        assert!(m.forget("note").await?);
                    } else {
                        m.store("note", "pressed flowers", Core, None).await?;
                    }
                    let last = m.store("note", "pilot vessel", Core, None);
                    tokio::pin!(last);
                    let current = tokio::select! {
                        res = &mut last => panic!("last inference ended early: {res:?}"),
                        gate = seen.recv() => gate.unwrap(),
                    };
                    let id = m.get("note").await?.unwrap().id;
                    assert_eq!(original != id, recreate);
                    // The key and text match, and the vector slot is empty. Only the
                    // row ID (recreate) or revision (A -> B -> A) can reject this result.
                    old.send(()).unwrap();
                    first.await?;
                    assert!(m.recall("mariner", 1, None, None, None).await?.is_empty());
                    current.send(()).unwrap();
                    last.await?;
                    anyhow::Ok(id)
                })
                .await??;
                drop(m);
                let reopened = db_with_journal(dir.path(), journal);
                let hits = reopened.recall("mariner", 1, None, None, None).await?;
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].id, id);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn repair_cancellation_then_resume_does_not_attach_a_stale_vector() -> Result<()> {
        for journal in [TursoJournalMode::Mvcc, TursoJournalMode::Wal] {
            check_repair_cancellation(journal).await?;
        }
        Ok(())
    }
    async fn check_repair_cancellation(journal: TursoJournalMode) -> Result<()> {
        use tokio::time::{Duration, timeout};
        let dir = tempfile::tempdir()?;
        let mut m = db_with_journal(dir.path(), journal);
        for (key, text) in [
            ("first", "mariner"),
            ("edit", "pilot vessel"),
            ("pending", "pilot vessel"),
        ] {
            m.store(key, text, Core, None).await?;
        }
        let edit = m.get("edit").await?.unwrap().id;
        let pending = m.get("pending").await?.unwrap().id;
        m.connection()
            .await?
            .execute("UPDATE shared SET embedding=NULL", ())
            .await?;
        let (asked, mut seen) = tokio::sync::mpsc::unbounded_channel();
        m.search.as_mut().unwrap().provider = Arc::new(Paused { asked });
        {
            let repair = m.reindex();
            tokio::pin!(repair);
            let pending_job = timeout(Duration::from_secs(10), async {
                tokio::select! {
                    res = &mut repair => panic!("repair ended early: {res:?}"),
                    old = seen.recv() => {
                        m.store("edit", "pressed flowers", Core, None).await?;
                        // Force the winner to be missing a vector: only the revision now guards against stale attachment.
                        m.connection().await?.execute("UPDATE shared SET embedding=NULL WHERE id=?", [edit.as_str()]).await?;
                        old.unwrap().send(()).unwrap();
                    }
                }
                tokio::select! {
                    res = &mut repair => panic!("second job not reached: {res:?}"),
                    gate = seen.recv() => Ok::<_, anyhow::Error>(gate.unwrap())
                }
            }).await??;
            assert!(!pending_job.is_closed());
        } // cancel by dropping the in-flight repair while the second job is waiting
        drop(m);
        let m = db_with_journal(dir.path(), journal);
        assert_eq!(m.reindex().await?, 2);
        assert_eq!(m.reindex().await?, 0);
        assert_eq!(m.get("edit").await?.unwrap().id, edit);
        assert_eq!(m.get("pending").await?.unwrap().id, pending);
        let hits = m.recall("mariner", 8, None, None, None).await?;
        assert!(hits.iter().any(|r| r.id == pending));
        assert!(!hits.iter().any(|r| r.id == edit));
        assert_eq!(
            m.recall("pressed flowers", 8, None, None, None).await?[0].id,
            edit
        );
        Ok(())
    }
}

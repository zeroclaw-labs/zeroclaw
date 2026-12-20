//! Cross-agent path-walk variant for Markdown-backed agents.

use super::traits::{Memory, MemoryCategory, MemoryEntry};
use anyhow::Result;
use async_trait::async_trait;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

pub struct MarkdownPeer {
    pub alias: String,
    pub memory: Arc<dyn Memory>,
    /// `None` exposes every category; `Some` exposes exact category names.
    pub allowed_categories: Option<HashSet<String>>,
}

/// Composed Markdown memory for one agent: own backend plus the
/// resolved peer set. Stores write only to the bound agent; recalls
/// union across own + peers with per-row alias attribution.
pub struct AgentScopedMarkdownMemory {
    /// The bound agent's alias. Used for attribution on the agent's
    /// own rows in the merged recall output.
    own_alias: String,
    /// The bound agent's MarkdownMemory pointing at
    /// `<install>/agents/<own_alias>/workspace/`.
    own: Arc<dyn Memory>,
    /// Resolved sibling agents this wrapper recalls from. Empty means
    /// jailed — the agent only sees its own rows. Same-backend
    /// invariant: every peer here is also Markdown-backed (the
    /// cross-reference validator rejects mismatched-backend allowlist
    /// entries at config load).
    peers: Vec<MarkdownPeer>,
}

impl AgentScopedMarkdownMemory {
    pub fn new(
        own_alias: impl Into<String>,
        own: Arc<dyn Memory>,
        peers: Vec<MarkdownPeer>,
    ) -> Self {
        Self {
            own_alias: own_alias.into(),
            own,
            peers,
        }
    }

    fn attribute(alias: &str, mut entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
        for entry in &mut entries {
            entry.key = format!("[{alias}] {}", entry.key);
            entry.agent_alias = Some(alias.to_string());
            entry.agent_id = Some(alias.to_string());
        }
        entries
    }

    /// Lighter-weight variant for non-merged reads (own-only `get`,
    /// `list`): set attribution without rewriting the key. Used by
    /// `get` / `list` where the row already comes from the bound
    /// agent's own backend and no `[alias]` namespacing is needed.
    fn stamp_attribution(alias: &str, mut entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
        for entry in &mut entries {
            entry.agent_alias = Some(alias.to_string());
            entry.agent_id = Some(alias.to_string());
        }
        entries
    }

    fn filter_peer_entries(
        categories: Option<&HashSet<String>>,
        entries: Vec<MemoryEntry>,
    ) -> Vec<MemoryEntry> {
        entries
            .into_iter()
            .filter(|entry| {
                categories.is_none_or(|allowed| allowed.contains(&entry.category.to_string()))
            })
            .collect()
    }

    fn rank_and_truncate(mut entries: Vec<MemoryEntry>, limit: usize) -> Vec<MemoryEntry> {
        // Stable sorting preserves the original source order on exact ties.
        entries.sort_by(|a, b| {
            let score_order = match (
                a.score.filter(|s| !s.is_nan()),
                b.score.filter(|s| !s.is_nan()),
            ) {
                (Some(a), Some(b)) => b.total_cmp(&a),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            score_order.then_with(|| b.timestamp.cmp(&a.timestamp))
        });
        entries.truncate(limit);
        entries
    }

    async fn recall_peer_with_category_refill(
        peer: &MarkdownPeer,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut fetch_limit = limit;
        loop {
            let rows = peer
                .memory
                .recall(query, fetch_limit, session_id, since, until)
                .await?;
            let backend_may_have_more = rows.len() >= fetch_limit;
            let filtered = Self::filter_peer_entries(peer.allowed_categories.as_ref(), rows);
            if filtered.len() >= limit || !backend_may_have_more {
                return Ok(filtered.into_iter().take(limit).collect());
            }

            let next_fetch_limit = fetch_limit.saturating_mul(2);
            if next_fetch_limit == fetch_limit {
                return Ok(filtered.into_iter().take(limit).collect());
            }
            fetch_limit = next_fetch_limit;
        }
    }
}

#[async_trait]
impl Memory for AgentScopedMarkdownMemory {
    fn name(&self) -> &str {
        // Identical to MarkdownMemory's name so dashboards and log
        // grep keep working.
        self.own.name()
    }

    async fn health_check(&self) -> bool {
        self.own.health_check().await
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.own.store(key, content, category, session_id).await
    }

    async fn store_with_metadata(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
    ) -> Result<()> {
        self.own
            .store_with_metadata(key, content, category, session_id, namespace, importance)
            .await
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        namespace: Option<&str>,
        importance: Option<f64>,
        _agent_id: Option<&str>,
    ) -> Result<()> {
        // Markdown attribution lives on the on-disk path; the bound
        // agent's MarkdownMemory always writes to its own dir, so the
        // caller-supplied agent_id is intentionally ignored here.
        self.own
            .store_with_metadata(key, content, category, session_id, namespace, importance)
            .await
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let mut merged = Self::attribute(
            &self.own_alias,
            self.own
                .recall(query, limit, session_id, since, until)
                .await?,
        );
        for peer in &self.peers {
            match Self::recall_peer_with_category_refill(
                peer, query, limit, session_id, since, until,
            )
            .await
            {
                Ok(rows) => merged.extend(Self::attribute(&peer.alias, rows)),
                Err(error) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"peer": peer.alias, "error": format!("{}", error)})
                        ),
                    "AgentScopedMarkdownMemory peer recall failed; continuing with other peers"
                ),
            }
        }
        Ok(Self::rank_and_truncate(merged, limit))
    }

    async fn recall_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        // Empty allowlist means "no extra restriction" — fall back to
        // the bound own + all peers union.
        if allowed_agent_ids.is_empty() {
            return self.recall(query, limit, session_id, since, until).await;
        }

        // The trait passes UUID strings; for Markdown the runtime
        // factory passes alias strings (Markdown has no UUID indirection
        // at the storage layer). We treat the strings as opaque
        // identifiers and intersect with own_alias + peer aliases.
        let mut merged = Vec::new();
        if allowed_agent_ids.contains(&self.own_alias.as_str()) {
            merged.extend(Self::attribute(
                &self.own_alias,
                self.own
                    .recall(query, limit, session_id, since, until)
                    .await?,
            ));
        }
        for peer in &self.peers {
            if !allowed_agent_ids.contains(&peer.alias.as_str()) {
                continue;
            }
            match Self::recall_peer_with_category_refill(
                peer, query, limit, session_id, since, until,
            )
            .await
            {
                Ok(rows) => merged.extend(Self::attribute(&peer.alias, rows)),
                Err(error) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"peer": peer.alias, "error": format!("{}", error)})
                        ),
                    "AgentScopedMarkdownMemory peer recall failed; continuing with other peers"
                ),
            }
        }
        Ok(Self::rank_and_truncate(merged, limit))
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        let entry = self.own.get(key).await?;
        Ok(entry.map(|mut e| {
            e.agent_alias = Some(self.own_alias.clone());
            e.agent_id = Some(self.own_alias.clone());
            e
        }))
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let entries = self.own.list(category, session_id).await?;
        Ok(Self::stamp_attribution(&self.own_alias, entries))
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        self.own.forget(key).await
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> Result<bool> {
        self.own.forget_for_agent(key, agent_id).await
    }

    async fn count(&self) -> Result<usize> {
        self.own.count().await
    }
}

impl ::zeroclaw_api::attribution::Attributable for AgentScopedMarkdownMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(
            ::zeroclaw_api::attribution::MemoryKind::AgentScopedMarkdown,
        )
    }
    fn alias(&self) -> &str {
        &self.own_alias
    }
}

#[cfg(test)]
mod tests {
    use super::super::markdown::MarkdownMemory;
    use super::*;
    use tempfile::TempDir;

    fn make_md(name: &str) -> (TempDir, MarkdownMemory) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mem = MarkdownMemory::new("markdown", &dir);
        (tmp, mem)
    }

    struct NamespacedTestMemory {
        entries: Vec<MemoryEntry>,
    }

    impl ::zeroclaw_api::attribution::Attributable for NamespacedTestMemory {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Memory(
                ::zeroclaw_api::attribution::MemoryKind::InMemory,
            )
        }

        fn alias(&self) -> &str {
            "namespaced-test"
        }
    }

    #[async_trait]
    impl Memory for NamespacedTestMemory {
        fn name(&self) -> &str {
            "namespaced-test"
        }

        async fn store(
            &self,
            _key: &str,
            _content: &str,
            _category: MemoryCategory,
            _session_id: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn recall(
            &self,
            _query: &str,
            limit: usize,
            _session_id: Option<&str>,
            _since: Option<&str>,
            _until: Option<&str>,
        ) -> Result<Vec<MemoryEntry>> {
            Ok(self.entries.iter().take(limit).cloned().collect())
        }

        async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
            Ok(self.entries.iter().find(|entry| entry.key == key).cloned())
        }

        async fn list(
            &self,
            _category: Option<&MemoryCategory>,
            _session_id: Option<&str>,
        ) -> Result<Vec<MemoryEntry>> {
            Ok(self.entries.clone())
        }

        async fn forget(&self, _key: &str) -> Result<bool> {
            Ok(false)
        }

        async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> Result<bool> {
            Ok(false)
        }

        async fn count(&self) -> Result<usize> {
            Ok(self.entries.len())
        }

        async fn health_check(&self) -> bool {
            true
        }

        async fn store_with_agent(
            &self,
            _key: &str,
            _content: &str,
            _category: MemoryCategory,
            _session_id: Option<&str>,
            _namespace: Option<&str>,
            _importance: Option<f64>,
            _agent_id: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn recall_for_agents(
            &self,
            _allowed_agent_ids: &[&str],
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> Result<Vec<MemoryEntry>> {
            self.recall(query, limit, session_id, since, until).await
        }
    }

    fn namespaced_entry(key: &str, namespace: &str) -> MemoryEntry {
        MemoryEntry {
            id: key.into(),
            key: key.into(),
            content: "needle".into(),
            category: MemoryCategory::Custom("family".into()),
            timestamp: "2026-08-24T00:00:00Z".into(),
            session_id: None,
            score: Some(1.0),
            namespace: namespace.into(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            principal_id: None,
            agent_alias: None,
            agent_id: None,
        }
    }

    #[tokio::test]
    async fn store_writes_only_to_own_backend() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");
        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: None,
            }],
        );

        scoped
            .store("k1", "alpha-only", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Recall returns only the alpha-attributed row; beta's
        // workspace was never written.
        let hits = scoped
            .recall("alpha-only", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].key.starts_with("[alpha] "),
            "own-backend rows must surface with [alpha] attribution"
        );
    }

    #[tokio::test]
    async fn recall_unions_own_and_peer_rows_with_attribution() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");

        // Seed the peer's MarkdownMemory directly so the recall has
        // something on the peer side to merge.
        peer_mem
            .store("shared", "beta-content", MemoryCategory::Core, None)
            .await
            .unwrap();

        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: None,
            }],
        );

        // Now seed the own side too.
        scoped
            .store("shared", "alpha-content", MemoryCategory::Core, None)
            .await
            .unwrap();

        let hits = scoped.recall("shared", 10, None, None, None).await.unwrap();
        let attribution_set: std::collections::HashSet<&str> =
            hits.iter().map(|h| h.key.as_str()).collect();
        assert!(
            attribution_set.iter().any(|k| k.starts_with("[alpha] ")),
            "merged recall must include alpha-attributed rows"
        );
        assert!(
            attribution_set.iter().any(|k| k.starts_with("[beta] ")),
            "merged recall must include beta-attributed rows"
        );
    }

    #[tokio::test]
    async fn recall_ranks_higher_scoring_peer_before_own() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");
        let query = "rust memory ranking";
        own.store("note", "rust", MemoryCategory::Core, None)
            .await
            .unwrap();
        peer_mem
            .store("note", query, MemoryCategory::Core, None)
            .await
            .unwrap();

        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: None,
            }],
        );

        let hits = scoped.recall(query, 1, None, None, None).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].agent_alias.as_deref(), Some("beta"));

        let hits = scoped
            .recall_for_agents(&["alpha", "beta"], query, 1, None, None, None)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].agent_alias.as_deref(), Some("beta"));
    }

    #[tokio::test]
    async fn recent_recall_ranks_newer_peer_and_preserves_exact_ties() {
        let (tmp_a, own) = make_md("alpha-ws");
        let (tmp_b, peer_mem) = make_md("beta-ws");
        let own_dir = tmp_a.path().join("alpha-ws/memory");
        let peer_dir = tmp_b.path().join("beta-ws/memory");
        for (dir, content) in [(&own_dir, "- own note\n"), (&peer_dir, "- peer note\n")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("2026-01-01.md"), content).unwrap();
        }

        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: None,
            }],
        );

        let hits = scoped.recall("*", 1, None, None, None).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].agent_alias.as_deref(), Some("alpha"));

        std::fs::write(peer_dir.join("2026-01-02.md"), "- newer peer note\n").unwrap();
        let hits = scoped.recall("*", 1, None, None, None).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].agent_alias.as_deref(), Some("beta"));
        assert_eq!(hits[0].timestamp, "2026-01-02");
    }

    #[test]
    fn rank_and_truncate_places_nan_after_real_scores() {
        let mut nan_entry = namespaced_entry("nan", "default");
        nan_entry.score = Some(f64::NAN);
        let mut real_entry = namespaced_entry("real", "default");
        real_entry.score = Some(0.5);

        let ranked = AgentScopedMarkdownMemory::rank_and_truncate(vec![nan_entry, real_entry], 1);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].key, "real");
    }

    #[tokio::test]
    async fn recall_filters_peer_rows_to_exact_grant_categories() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");
        peer_mem
            .store("allowed", "beta core", MemoryCategory::Core, None)
            .await
            .unwrap();
        peer_mem
            .store("blocked", "beta daily", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: Some(["core".to_string()].into_iter().collect()),
            }],
        );

        let allowed = scoped.recall("core", 10, None, None, None).await.unwrap();
        assert!(
            allowed
                .iter()
                .any(|entry| entry.content.contains("beta core"))
        );

        let blocked = scoped.recall("daily", 10, None, None, None).await.unwrap();
        assert!(
            !blocked
                .iter()
                .any(|entry| entry.content.contains("beta daily"))
        );
    }

    #[tokio::test]
    async fn recall_refills_peer_rows_after_denied_matches_consume_limit() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");

        for idx in 0..12 {
            peer_mem
                .store(
                    &format!("denied-{idx}"),
                    "needle denied row",
                    MemoryCategory::Core,
                    None,
                )
                .await
                .unwrap();
        }
        peer_mem
            .store("allowed", "needle allowed row", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: Some(["daily".to_string()].into_iter().collect()),
            }],
        );

        let results = scoped.recall("needle", 1, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].content.contains("needle allowed row"));
    }

    #[tokio::test]
    async fn namespaced_recall_refills_markdown_peer_rows() {
        let own = NamespacedTestMemory {
            entries: Vec::new(),
        };
        let peer = NamespacedTestMemory {
            entries: vec![
                namespaced_entry("peer-other", "other"),
                namespaced_entry("peer-wanted", "wanted"),
            ],
        };
        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer),
                allowed_categories: None,
            }],
        );

        for query in ["needle", "*"] {
            let results = scoped
                .recall_namespaced("wanted", query, 1, None, None, None)
                .await
                .unwrap();
            assert_eq!(results.len(), 1, "query={query}");
            assert_eq!(results[0].key, "[beta] peer-wanted", "query={query}");
        }
    }

    #[tokio::test]
    async fn recall_for_agents_filters_to_alias_intersection() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");

        peer_mem
            .store("peer-only", "beta-content", MemoryCategory::Core, None)
            .await
            .unwrap();

        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: None,
            }],
        );

        // Caller asks ONLY for alpha — beta rows must not surface.
        let hits = scoped
            .recall_for_agents(&["alpha"], "peer-only", 10, None, None, None)
            .await
            .unwrap();
        assert!(
            !hits.iter().any(|h| h.key.starts_with("[beta] ")),
            "caller-restricted recall must drop unlisted peer rows"
        );

        // Caller asks ONLY for beta — alpha (own) rows must not surface.
        let hits = scoped
            .recall_for_agents(&["beta"], "peer-only", 10, None, None, None)
            .await
            .unwrap();
        assert!(
            !hits.iter().any(|h| h.key.starts_with("[alpha] ")),
            "caller-restricted recall must drop own rows when own is not on the caller list"
        );
        assert!(
            hits.iter().any(|h| h.key.starts_with("[beta] ")),
            "caller-restricted recall must include the requested peer's rows"
        );
    }

    // Dashboard parity with SQL backends: every row surfaced through the
    // Markdown wrapper must carry `agent_alias` (and `agent_id`) so the
    // /api/memory response renders the agent chip correctly, the same as
    // SQL JOIN-resolved rows.
    #[tokio::test]
    async fn list_and_get_stamp_agent_alias_for_dashboard_parity() {
        let (_tmp, own) = make_md("alpha-ws");
        let scoped = AgentScopedMarkdownMemory::new("alpha", Arc::new(own), vec![]);

        scoped
            .store("note", "preferences", MemoryCategory::Core, None)
            .await
            .unwrap();

        let list_rows = scoped.list(None, None).await.unwrap();
        assert!(!list_rows.is_empty(), "list must return the stored row");
        for row in &list_rows {
            assert_eq!(
                row.agent_alias.as_deref(),
                Some("alpha"),
                "list rows must be stamped with the bound agent's alias"
            );
            assert_eq!(
                row.agent_id.as_deref(),
                Some("alpha"),
                "agent_id mirrors agent_alias on Markdown (no UUID indirection)"
            );
        }

        let key = &list_rows[0].key;
        let got = scoped
            .get(key)
            .await
            .unwrap()
            .expect("get must find the row");
        assert_eq!(got.agent_alias.as_deref(), Some("alpha"));
        assert_eq!(got.agent_id.as_deref(), Some("alpha"));
    }

    // The recall path's `[alpha] ` key-prefix attribution must coexist
    // with the new field-level attribution. The fields are what the
    // dashboard reads; the prefix is what prompts / logs read.
    #[tokio::test]
    async fn recall_attribution_carries_through_both_key_prefix_and_alias_field() {
        let (_tmp_a, own) = make_md("alpha-ws");
        let (_tmp_b, peer_mem) = make_md("beta-ws");
        peer_mem
            .store("peer-note", "from beta", MemoryCategory::Core, None)
            .await
            .unwrap();
        let scoped = AgentScopedMarkdownMemory::new(
            "alpha",
            Arc::new(own),
            vec![MarkdownPeer {
                alias: "beta".into(),
                memory: Arc::new(peer_mem),
                allowed_categories: None,
            }],
        );
        scoped
            .store("own-note", "from alpha", MemoryCategory::Core, None)
            .await
            .unwrap();

        let hits = scoped.recall("from", 10, None, None, None).await.unwrap();
        let alpha_hit = hits.iter().find(|h| h.key.starts_with("[alpha] ")).unwrap();
        let beta_hit = hits.iter().find(|h| h.key.starts_with("[beta] ")).unwrap();
        assert_eq!(alpha_hit.agent_alias.as_deref(), Some("alpha"));
        assert_eq!(beta_hit.agent_alias.as_deref(), Some("beta"));
    }
}

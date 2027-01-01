use super::traits::{
    ExportFilter, Memory, MemoryCategory, MemoryEntry, PrincipalScope, ProceduralMessage,
    RecallOptions, StoreOptions,
};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A resolved cross-agent memory grant. `None` means all categories are
/// visible; `Some` is an exact category-name allowlist.
#[derive(Debug, Clone)]
pub struct AgentMemoryGrant {
    pub agent_id: String,
    pub categories: Option<HashSet<String>>,
}

impl AgentMemoryGrant {
    #[must_use]
    pub fn unrestricted(agent_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            categories: None,
        }
    }
}

pub struct AgentScopedMemory {
    /// The wrapped backend. `Arc<dyn Memory>` to slot into the existing
    /// per-install plumbing while the runtime factory hands out one
    /// instance per agent.
    inner: Arc<dyn Memory>,
    /// The bound agent's UUID (from `agents.id`). Stamped on every
    /// write through this wrapper.
    agent_id: String,
    /// Set of agent UUIDs this wrapper recalls from. Always contains
    /// [`Self::agent_id`] (an agent always sees its own rows); any
    /// additional UUIDs come from the configured `read_memory_from`
    /// allowlist resolved at construction.
    allowed_agent_ids: HashSet<String>,
    /// Optional exact category allowlists keyed by resolved agent UUID.
    /// The bound agent is always inserted with `None` so it sees all of its
    /// own rows regardless of sibling grants.
    allowed_categories: HashMap<String, Option<HashSet<String>>>,
}

impl AgentScopedMemory {
    #[must_use]
    pub fn new(
        inner: Arc<dyn Memory>,
        agent_id: impl Into<String>,
        allowed_sibling_agent_ids: impl IntoIterator<Item = String>,
    ) -> Self {
        let grants = allowed_sibling_agent_ids
            .into_iter()
            .map(AgentMemoryGrant::unrestricted);
        Self::new_with_grants(inner, agent_id, grants)
    }

    /// Construct a scoped wrapper with per-agent category grants.
    pub fn new_with_grants(
        inner: Arc<dyn Memory>,
        agent_id: impl Into<String>,
        grants: impl IntoIterator<Item = AgentMemoryGrant>,
    ) -> Self {
        let agent_id = agent_id.into();
        let mut allowed_agent_ids = HashSet::new();
        let mut allowed_categories = HashMap::new();
        for grant in grants {
            allowed_agent_ids.insert(grant.agent_id.clone());
            match allowed_categories.entry(grant.agent_id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(grant.categories);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    // Duplicate grants are invalid configuration. If one
                    // reaches this lower-level constructor despite the
                    // factory guard, deny the source completely rather than
                    // letting iteration order widen a scoped grant.
                    entry.insert(Some(HashSet::new()));
                }
            }
        }
        allowed_agent_ids.insert(agent_id.clone());
        allowed_categories.insert(agent_id.clone(), None);
        Self {
            inner,
            agent_id,
            allowed_agent_ids,
            allowed_categories,
        }
    }

    /// Build a `Vec<&str>` of the allowlist for passing to the
    /// `Memory::recall_for_agents` trait method, which takes a
    /// borrowed slice. Stable iteration order is not required.
    fn allowed_slice(&self) -> Vec<&str> {
        self.allowed_agent_ids.iter().map(String::as_str).collect()
    }

    fn entry_allowed(&self, entry: &MemoryEntry) -> bool {
        let Some(agent_id) = entry.agent_id.as_deref() else {
            return false;
        };
        let Some(categories) = self.allowed_categories.get(agent_id) else {
            return false;
        };
        categories
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&entry.category.to_string()))
    }

    fn filter_entries(&self, entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
        entries
            .into_iter()
            .filter(|entry| self.entry_allowed(entry))
            .collect()
    }

    fn filter_attributed_entries(&self, entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
        entries
            .into_iter()
            .filter(|entry| entry.agent_id.is_some() && self.entry_allowed(entry))
            .collect()
    }

    async fn recall_with_category_refill(
        &self,
        query: &str,
        limit: usize,
        options: RecallOptions<'_>,
        prompt_only: bool,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut fetch_limit = limit;
        loop {
            // Prompt recall drops raw autosaves before the backend limit; the
            // agent allowlist is always set by the callers below.
            let entries = if prompt_only {
                self.inner
                    .recall_for_prompt_for_agents(
                        options.allowed_agent_ids.unwrap_or(&[]),
                        query,
                        fetch_limit,
                        options.session_id,
                    )
                    .await?
            } else {
                self.inner
                    .recall_with_options(query, fetch_limit, options)
                    .await?
            };
            let backend_may_have_more = entries.len() >= fetch_limit;
            let filtered = self.filter_entries(entries);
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
impl Memory for AgentScopedMemory {
    fn name(&self) -> &str {
        // Kept identical to the inner backend so existing log lines
        // and dashboards keep working; the wrapper's existence is
        // visible only through the `agent_alias` tracing field bound
        // at agent-loop entry.
        self.inner.name()
    }

    // Private-plane operations already carry the authorized owner and agent
    // alias in `scope`. Forward them to the backend; the UUID-based shared
    // agent grants above must never replace that ownership predicate.
    async fn store_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.inner
            .store_for_principal(scope, key, content, category, session_id)
            .await
    }

    async fn recall_for_prompt_for_principal(
        &self,
        scope: &PrincipalScope,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.inner
            .recall_for_prompt_for_principal(scope, query, limit, session_id)
            .await
    }

    async fn recall_for_principal(
        &self,
        scope: &PrincipalScope,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.inner
            .recall_for_principal(scope, query, limit, session_id, since, until)
            .await
    }

    async fn list_for_principal(
        &self,
        scope: &PrincipalScope,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.inner
            .list_for_principal(scope, category, session_id)
            .await
    }

    async fn get_for_principal(
        &self,
        scope: &PrincipalScope,
        key: &str,
    ) -> Result<Option<MemoryEntry>> {
        self.inner.get_for_principal(scope, key).await
    }

    async fn forget_for_principal(&self, scope: &PrincipalScope, key: &str) -> Result<bool> {
        self.inner.forget_for_principal(scope, key).await
    }

    async fn count_for_principal(&self, scope: &PrincipalScope) -> Result<usize> {
        self.inner.count_for_principal(scope).await
    }

    async fn export_for_principal(
        &self,
        scope: &PrincipalScope,
        filter: &ExportFilter,
    ) -> Result<Vec<MemoryEntry>> {
        self.inner.export_for_principal(scope, filter).await
    }

    async fn purge_namespace_for_principal(
        &self,
        scope: &PrincipalScope,
        namespace: &str,
    ) -> Result<usize> {
        self.inner
            .purge_namespace_for_principal(scope, namespace)
            .await
    }

    async fn purge_session_for_principal(
        &self,
        scope: &PrincipalScope,
        session_id: &str,
    ) -> Result<usize> {
        self.inner
            .purge_session_for_principal(scope, session_id)
            .await
    }

    async fn health_check(&self) -> bool {
        self.inner.health_check().await
    }

    fn refresh_embedder(
        &self,
        model_provider: &str,
        api_key: Option<&str>,
        model: &str,
        dimensions: usize,
    ) {
        // Transparent wrapper: forward the embedder refresh to the wrapped
        // per-agent backend so an active agent's memory stops using a stale
        // endpoint/key after a provider-profile `config/set`
        self.inner
            .refresh_embedder(model_provider, api_key, model, dimensions);
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.inner
            .store_with_agent(
                key,
                content,
                category,
                session_id,
                None,
                None,
                Some(&self.agent_id),
            )
            .await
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
        self.inner
            .store_with_agent(
                key,
                content,
                category,
                session_id,
                namespace,
                importance,
                Some(&self.agent_id),
            )
            .await
    }

    async fn store_with_options(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
    ) -> Result<()> {
        self.inner
            .store_with_options_and_agent(
                key,
                content,
                category,
                session_id,
                options,
                Some(&self.agent_id),
            )
            .await
    }

    async fn store_with_options_and_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        options: StoreOptions,
        agent_id: Option<&str>,
    ) -> Result<()> {
        if let Some(requested) = agent_id
            && requested != self.agent_id
        {
            anyhow::bail!(
                "AgentScopedMemory refuses store_with_options_and_agent for foreign agent_id; use a wrapper bound to the target agent"
            );
        }
        self.store_with_options(key, content, category, session_id, options)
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
        agent_id: Option<&str>,
    ) -> Result<()> {
        if let Some(requested) = agent_id
            && requested != self.agent_id
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "bound_agent": self.agent_id,
                        "requested_agent": requested,
                        "key": key,
                    })),
                "store_with_agent refused: foreign agent_id"
            );
            anyhow::bail!(
                "AgentScopedMemory refuses store_with_agent for foreign agent_id; use a wrapper bound to the target agent"
            );
        }
        self.inner
            .store_with_agent(
                key,
                content,
                category,
                session_id,
                namespace,
                importance,
                Some(&self.agent_id),
            )
            .await
    }

    async fn recall_for_prompt(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let allowed = self.allowed_slice();
        let options = RecallOptions::new(session_id, None, None).for_agents(&allowed);
        self.recall_with_category_refill(query, limit, options, true)
            .await
    }

    async fn recall_for_prompt_for_agents(
        &self,
        caller_allowed: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if caller_allowed.is_empty() {
            return self.recall_for_prompt(query, limit, session_id).await;
        }
        let intersected: Vec<&str> = caller_allowed
            .iter()
            .copied()
            .filter(|id| self.allowed_agent_ids.contains(*id))
            .collect();
        if intersected.is_empty() {
            return Ok(Vec::new());
        }
        let options = RecallOptions::new(session_id, None, None).for_agents(&intersected);
        self.recall_with_category_refill(query, limit, options, true)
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
        self.recall_with_options(query, limit, RecallOptions::new(session_id, since, until))
            .await
    }

    async fn recall_for_agents(
        &self,
        caller_allowed: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let options = RecallOptions::new(session_id, since, until).for_agents(caller_allowed);
        self.recall_with_options(query, limit, options).await
    }

    async fn recall_with_options(
        &self,
        query: &str,
        limit: usize,
        options: RecallOptions<'_>,
    ) -> Result<Vec<MemoryEntry>> {
        let allowed = match options.allowed_agent_ids {
            None | Some([]) => self.allowed_slice(),
            Some(ids) => ids
                .iter()
                .copied()
                .filter(|id| self.allowed_agent_ids.contains(*id))
                .collect(),
        };
        if allowed.is_empty() {
            return Ok(Vec::new());
        }
        self.recall_with_category_refill(query, limit, options.for_agents(&allowed), false)
            .await
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        if let Some(own) = self.inner.get_for_agent(key, &self.agent_id).await?
            && self.entry_allowed(&own)
        {
            return Ok(Some(own));
        }
        for sibling in &self.allowed_agent_ids {
            if sibling == &self.agent_id {
                continue;
            }
            if let Some(hit) = self.inner.get_for_agent(key, sibling).await?
                && self.entry_allowed(&hit)
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    async fn get_for_agent(&self, key: &str, agent_id: &str) -> Result<Option<MemoryEntry>> {
        if agent_id != self.agent_id && !self.allowed_agent_ids.iter().any(|a| a == agent_id) {
            return Ok(None);
        }
        self.inner
            .get_for_agent(key, agent_id)
            .await
            .map(|entry| entry.filter(|entry| self.entry_allowed(entry)))
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let entries = self.inner.list(category, session_id).await?;
        Ok(self.filter_attributed_entries(entries))
    }

    async fn supersede(&self, ids: &[String], replacement: &str) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.inner
            .supersede_for_agent(ids, replacement, &self.agent_id)
            .await
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        if self.inner.forget_for_agent(key, &self.agent_id).await? {
            return Ok(true);
        }
        match self.inner.get(key).await? {
            None => Ok(false),
            Some(entry) => match entry.agent_id.as_deref() {
                Some(other) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "key": key,
                                "row_agent": other,
                                "bound_agent": self.agent_id,
                            })),
                        "forget refused: row attributed to a different agent"
                    );
                    anyhow::bail!(
                        "AgentScopedMemory refuses to forget cross-agent row: key attributed to agent other than the bound agent"
                    );
                }
                None => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "key": key,
                                "bound_agent": self.agent_id,
                            })),
                        "forget refused: row has no agent attribution"
                    );
                    anyhow::bail!(
                        "AgentScopedMemory refuses to forget unattributed row: legacy or backend without per-agent tracking; resolve via an admin Memory handle"
                    );
                }
            },
        }
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> Result<bool> {
        // Only the bound agent can delete its own row through the
        // wrapper. Allowlist grants recall, never delete.
        if agent_id != self.agent_id {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "key": key,
                        "row_agent": agent_id,
                        "bound_agent": self.agent_id,
                    })),
                "forget_for_agent refused: cross-agent delete through wrapper"
            );
            anyhow::bail!(
                "AgentScopedMemory refuses cross-agent forget_for_agent: bound agent and target agent differ"
            );
        }
        self.inner.forget_for_agent(key, agent_id).await
    }

    async fn count(&self) -> Result<usize> {
        // Scope to the bound + allowlisted agents so a wrapper-using
        // caller does not see the install-wide row total.
        let entries = self.inner.list(None, None).await?;
        Ok(self.filter_attributed_entries(entries).len())
    }

    async fn purge_namespace(&self, namespace: &str) -> Result<usize> {
        // Bulk cross-agent destruction has no agent-scoped form on the
        // trait. Refuse rather than passing through; the operator path
        // for purges is an admin Memory handle, not an agent loop.
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "namespace": namespace,
                    "bound_agent": self.agent_id,
                })),
            "purge_namespace refused: cross-agent bulk delete requires an admin Memory handle"
        );
        anyhow::bail!(
            "AgentScopedMemory refuses purge_namespace: cross-agent bulk delete must run through an admin Memory handle"
        );
    }

    async fn purge_session(&self, session_id: &str) -> Result<usize> {
        // Bulk session deletes must be scoped by both session and bound
        // agent at the backend boundary. Listing a session and deleting by
        // `(key, agent_id)` can delete the bound agent's row from a
        // different session when keys collide.
        self.inner
            .purge_session_for_agent(session_id, &self.agent_id)
            .await
    }

    async fn reindex(&self) -> Result<usize> {
        if self.inner.role()
            == ::zeroclaw_api::attribution::Role::Memory(
                ::zeroclaw_api::attribution::MemoryKind::Turso,
            )
        {
            anyhow::bail!("install-wide Turso embedding repair requires an operator memory handle");
        }
        // Reindex is an admin-shaped op (rebuilds FTS / re-embeds
        // missing vectors). Touching the inner backend here is
        // contained: it does not mutate row attribution or expose
        // cross-agent content to the caller.
        self.inner.reindex().await
    }

    async fn store_procedural(
        &self,
        messages: &[ProceduralMessage],
        session_id: Option<&str>,
    ) -> Result<()> {
        self.inner.store_procedural(messages, session_id).await
    }

    async fn recall_namespaced(
        &self,
        namespace: &str,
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
            let entries = self
                .recall(query, fetch_limit, session_id, since, until)
                .await?;
            let backend_may_have_more = entries.len() >= fetch_limit;
            let filtered: Vec<MemoryEntry> = entries
                .into_iter()
                .filter(|e| e.namespace == namespace)
                .take(limit)
                .collect();
            if filtered.len() >= limit || !backend_may_have_more {
                return Ok(filtered);
            }

            let next_fetch_limit = fetch_limit.saturating_mul(2);
            if next_fetch_limit == fetch_limit {
                return Ok(filtered);
            }
            fetch_limit = next_fetch_limit;
        }
    }

    async fn export(&self, filter: &ExportFilter) -> Result<Vec<MemoryEntry>> {
        let entries = self
            .list(filter.category.as_ref(), filter.session_id.as_deref())
            .await?;
        Ok(entries
            .into_iter()
            .filter(|e| {
                if let Some(ref ns) = filter.namespace
                    && e.namespace != *ns
                {
                    return false;
                }
                crate::timestamp_in_range(
                    &e.timestamp,
                    filter.since.as_deref(),
                    filter.until.as_deref(),
                )
            })
            .collect())
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> Result<String> {
        self.inner.ensure_agent_uuid(alias).await
    }
}

impl ::zeroclaw_api::attribution::Attributable for AgentScopedMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(
            ::zeroclaw_api::attribution::MemoryKind::AgentScoped,
        )
    }
    fn alias(&self) -> &str {
        &self.agent_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::SqliteMemory;
    use crate::traits::{MemoryKind, SemanticSubtype};
    use tempfile::TempDir;
    use zeroclaw_api::embedding::EmbeddingProvider;
    use zeroclaw_config::schema::SearchMode;

    fn fresh_sqlite() -> (TempDir, Arc<SqliteMemory>) {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("test", tmp.path()).unwrap();
        (tmp, Arc::new(mem))
    }

    /// The query text alone maps to the live vector axis. Stored rows stay
    /// FTS-only, which makes the test exercise FTS normalization in the real
    /// `AgentScopedMemory -> recall_for_agents -> SqliteMemory` path.
    struct SessionScopeEmbedding;

    #[async_trait::async_trait]
    impl EmbeddingProvider for SessionScopeEmbedding {
        fn name(&self) -> &str {
            "session-scope"
        }

        fn dimensions(&self) -> usize {
            2
        }

        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    if *text == "archive axis bridge cipher delta ember frost glyph" {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }
    }

    fn fresh_live_sqlite() -> (TempDir, Arc<SqliteMemory>) {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            Arc::new(SessionScopeEmbedding),
            0.7,
            0.3,
            1000,
            None,
            SearchMode::default(),
        )
        .unwrap();
        (tmp, Arc::new(mem))
    }

    fn as_dyn(inner: Arc<SqliteMemory>) -> Arc<dyn Memory> {
        inner
    }

    async fn provision_agents(inner: &Arc<SqliteMemory>, aliases: &[&str]) -> Vec<String> {
        let mut uuids = Vec::with_capacity(aliases.len());
        for alias in aliases {
            uuids.push(inner.ensure_agent_uuid(alias).await.unwrap());
        }
        uuids
    }

    #[test]
    fn refresh_embedder_forwards_to_inner_backend() {
        let (_tmp, inner) = fresh_sqlite();
        let wrapper =
            AgentScopedMemory::new(as_dyn(inner.clone()), "agent-1", Vec::<String>::new());
        assert_eq!(inner.embedder_dimensions(), 0);

        Memory::refresh_embedder(
            &wrapper,
            "openai",
            Some("sk-test"),
            "text-embedding-3-small",
            1536,
        );

        assert_eq!(
            inner.embedder_dimensions(),
            1536,
            "AgentScopedMemory must forward refresh_embedder to the wrapped backend"
        );
    }

    #[tokio::test]
    async fn store_routes_through_store_with_agent_and_persists_attribution() {
        let (_tmp, inner) = fresh_sqlite();
        let alpha = inner.ensure_agent_uuid("alpha").await.unwrap();
        let wrapper = AgentScopedMemory::new(as_dyn(inner.clone()), &alpha, Vec::<String>::new());

        wrapper
            .store("k1", "v1", MemoryCategory::Core, None)
            .await
            .unwrap();

        // Recall via the wrapper's bound allowlist returns the entry.
        let hits = wrapper.recall("k1", 10, None, None, None).await.unwrap();
        assert!(
            hits.iter().any(|e| e.key == "k1"),
            "wrapper recall must find rows it just stored"
        );
    }

    #[tokio::test]
    async fn store_with_options_preserves_full_metadata_and_attribution() {
        let (_tmp, inner) = fresh_sqlite();
        let alpha = inner.ensure_agent_uuid("alpha").await.unwrap();
        let wrapper = AgentScopedMemory::new(as_dyn(inner.clone()), &alpha, Vec::<String>::new());

        wrapper
            .store_with_options(
                "decision",
                "Use staged rollout",
                MemoryCategory::Core,
                Some("session-1"),
                StoreOptions {
                    namespace: Some("operations".into()),
                    importance: Some(0.9),
                    kind: Some(MemoryKind::Semantic(SemanticSubtype::Decision)),
                    pinned: true,
                    tenant_id: Some("tenant-a".into()),
                },
            )
            .await
            .unwrap();

        let entry = inner
            .get_for_agent("decision", &alpha)
            .await
            .unwrap()
            .expect("bound agent row should persist");
        assert_eq!(entry.agent_id.as_deref(), Some(alpha.as_str()));
        assert_eq!(entry.namespace, "operations");
        assert_eq!(entry.importance, Some(0.9));
        assert_eq!(
            entry.kind,
            Some(MemoryKind::Semantic(SemanticSubtype::Decision))
        );
        assert!(entry.pinned);
        assert_eq!(entry.tenant_id.as_deref(), Some("tenant-a"));
    }

    #[tokio::test]
    async fn recall_excludes_other_agent_rows_when_allowlist_omits_them() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "other"]).await;
        let alpha_uuid = &uuids[0];
        let other_uuid = &uuids[1];

        // Pre-seed with rows attributed to the OTHER agent.
        inner
            .store_with_agent(
                "other-key",
                "other-val",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(other_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, Vec::<String>::new());

        let hits = wrapper
            .recall("other-key", 10, None, None, None)
            .await
            .unwrap();
        assert!(
            !hits.iter().any(|e| e.key == "other-key"),
            "rows attributed to a non-allowlisted agent must not surface"
        );
    }

    #[tokio::test]
    async fn recall_includes_allowlisted_sibling_rows() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        inner
            .store_with_agent(
                "sibling-key",
                "sibling-val",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, vec![beta_uuid.clone()]);

        let hits = wrapper
            .recall("sibling-key", 10, None, None, None)
            .await
            .unwrap();
        assert!(
            hits.iter().any(|e| e.key == "sibling-key"),
            "rows attributed to an allowlisted sibling must surface"
        );
    }

    #[tokio::test]
    async fn category_grant_filters_sibling_rows_but_not_own_rows() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        inner
            .store_with_agent(
                "beta-family",
                "beta family",
                MemoryCategory::Custom("family".into()),
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();
        inner
            .store_with_agent(
                "beta-daily",
                "beta daily",
                MemoryCategory::Daily,
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new_with_grants(
            as_dyn(inner),
            alpha_uuid,
            [AgentMemoryGrant {
                agent_id: beta_uuid.clone(),
                categories: Some(["family".to_string()].into_iter().collect()),
            }],
        );

        let family = wrapper.recall("beta", 10, None, None, None).await.unwrap();
        assert!(family.iter().any(|entry| entry.key == "beta-family"));
        assert!(!family.iter().any(|entry| entry.key == "beta-daily"));

        wrapper
            .store("own-daily", "own daily", MemoryCategory::Daily, None)
            .await
            .unwrap();
        let own = wrapper
            .recall("own daily", 10, None, None, None)
            .await
            .unwrap();
        assert!(own.iter().any(|entry| entry.key == "own-daily"));
    }

    #[tokio::test]
    async fn category_grant_refills_after_denied_rows_consume_limit() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        for idx in 0..12 {
            inner
                .store_with_agent(
                    &format!("beta-denied-{idx}"),
                    "needle denied row",
                    MemoryCategory::Daily,
                    None,
                    None,
                    None,
                    Some(beta_uuid),
                )
                .await
                .unwrap();
        }
        inner
            .store_with_agent(
                "beta-allowed",
                "needle allowed row",
                MemoryCategory::Custom("family".into()),
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new_with_grants(
            as_dyn(inner),
            alpha_uuid,
            [AgentMemoryGrant {
                agent_id: beta_uuid.clone(),
                categories: Some(["family".to_string()].into_iter().collect()),
            }],
        );

        let results = wrapper.recall("needle", 1, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "beta-allowed");
    }

    #[tokio::test]
    async fn category_grant_refills_recent_rows_after_denied_matches_consume_limit() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        inner
            .store_with_agent(
                "beta-allowed",
                "recent allowed row",
                MemoryCategory::Custom("family".into()),
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();
        for idx in 0..12 {
            inner
                .store_with_agent(
                    &format!("beta-denied-{idx}"),
                    "recent denied row",
                    MemoryCategory::Daily,
                    None,
                    None,
                    None,
                    Some(beta_uuid),
                )
                .await
                .unwrap();
        }

        let wrapper = AgentScopedMemory::new_with_grants(
            as_dyn(inner),
            alpha_uuid,
            [AgentMemoryGrant {
                agent_id: beta_uuid.clone(),
                categories: Some(["family".to_string()].into_iter().collect()),
            }],
        );

        let results = wrapper.recall("*", 1, None, None, None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "beta-allowed");
    }

    #[tokio::test]
    async fn namespaced_recall_refills_after_allowed_rows_in_other_namespaces() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        inner
            .store_with_agent(
                "beta-wanted",
                "needle wanted",
                MemoryCategory::Custom("family".into()),
                None,
                Some("wanted"),
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();
        for idx in 0..2 {
            inner
                .store_with_agent(
                    &format!("beta-other-{idx}"),
                    "needle other",
                    MemoryCategory::Custom("family".into()),
                    None,
                    Some("other"),
                    None,
                    Some(beta_uuid),
                )
                .await
                .unwrap();
        }

        let wrapper = AgentScopedMemory::new_with_grants(
            as_dyn(inner),
            alpha_uuid,
            [AgentMemoryGrant {
                agent_id: beta_uuid.clone(),
                categories: Some(["family".to_string()].into_iter().collect()),
            }],
        );

        for query in ["needle", "*"] {
            let results = wrapper
                .recall_namespaced("wanted", query, 1, None, None, None)
                .await
                .unwrap();
            assert_eq!(results.len(), 1, "query={query}");
            assert_eq!(results[0].key, "beta-wanted", "query={query}");
        }
    }

    #[tokio::test]
    async fn live_vector_recall_scopes_fts_before_ranking_and_keeps_allowed_agents() {
        let (_tmp, inner) = fresh_live_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta", "foreign"]).await;
        let alpha = &uuids[0];
        let beta = &uuids[1];
        let foreign = &uuids[2];
        let query = "archive axis bridge cipher delta ember frost glyph";
        let excluded_session_match = format!("{} ", query).repeat(16);
        let excluded_agent_match = format!("{} ", query).repeat(20);

        inner
            .store_with_agent(
                "current_eligible",
                "archive",
                MemoryCategory::Conversation,
                Some("current-session"),
                None,
                None,
                Some(alpha),
            )
            .await
            .unwrap();
        inner
            .store_with_agent(
                "other_session_stronger",
                &excluded_session_match,
                MemoryCategory::Conversation,
                Some("other-session"),
                None,
                None,
                Some(alpha),
            )
            .await
            .unwrap();
        for (key, category) in [
            ("foreign_global_core", MemoryCategory::Core),
            ("foreign_global_daily", MemoryCategory::Daily),
        ] {
            inner
                .store_with_agent(
                    key,
                    "archive foreign note",
                    category,
                    None,
                    None,
                    None,
                    Some(foreign),
                )
                .await
                .unwrap();
        }
        inner
            .store_with_agent(
                "foreign_agent_stronger",
                &excluded_agent_match,
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(foreign),
            )
            .await
            .unwrap();
        inner
            .store_with_agent(
                "allowlisted_global",
                "archive shared note",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(beta),
            )
            .await
            .unwrap();

        let current_id = inner
            .get_for_agent("current_eligible", alpha)
            .await
            .unwrap()
            .expect("current eligible row must exist")
            .id;
        let excluded_id = inner
            .get_for_agent("other_session_stronger", alpha)
            .await
            .unwrap()
            .expect("other-session row must exist")
            .id;
        let foreign_agent_id = inner
            .get_for_agent("foreign_agent_stronger", foreign)
            .await
            .unwrap()
            .expect("foreign-agent row must exist")
            .id;
        let unscoped_fts = {
            let conn = inner.connection().lock();
            SqliteMemory::fts5_search(&conn, query, 10).unwrap()
        };
        let eligible_raw_score = unscoped_fts
            .iter()
            .find(|(id, _)| id == &current_id)
            .map(|(_, score)| *score)
            .expect("current-session row must match the unscoped FTS query");
        let excluded_raw_score = unscoped_fts
            .iter()
            .find(|(id, _)| id == &excluded_id)
            .map(|(_, score)| *score)
            .expect("other-session row must match the unscoped FTS query");
        let foreign_agent_raw_score = unscoped_fts
            .iter()
            .find(|(id, _)| id == &foreign_agent_id)
            .map(|(_, score)| *score)
            .expect("foreign-agent row must match the unscoped FTS query");
        assert!(
            excluded_raw_score > eligible_raw_score * 2.5,
            "the excluded row must be strong enough to reproduce batch normalization pressure: excluded={excluded_raw_score}, eligible={eligible_raw_score}"
        );
        assert!(
            foreign_agent_raw_score > eligible_raw_score * 2.5,
            "the foreign-agent row must be strong enough to reproduce agent-scope normalization pressure: foreign={foreign_agent_raw_score}, eligible={eligible_raw_score}"
        );

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha, vec![beta.clone()]);
        let hits = wrapper
            .recall(query, 10, Some("current-session"), None, None)
            .await
            .unwrap();
        let keys: Vec<&str> = hits.iter().map(|entry| entry.key.as_str()).collect();
        let eligible_score = hits
            .iter()
            .find(|entry| entry.key == "current_eligible")
            .and_then(|entry| entry.score)
            .expect("the current-session FTS candidate must be recalled");

        assert!(
            eligible_score >= 0.4,
            "excluded session/agent rows must not depress the best eligible FTS score below the default relevance floor: {eligible_score}"
        );
        assert!(
            keys.contains(&"allowlisted_global"),
            "an explicitly allowlisted sibling's durable global row must remain visible: {keys:?}"
        );
        assert!(
            !keys.contains(&"other_session_stronger"),
            "rows bound to another session must not surface: {keys:?}"
        );
        assert!(
            !keys.contains(&"foreign_agent_stronger"),
            "rows bound to a non-allowlisted agent must not surface or depress allowed scores: {keys:?}"
        );
        assert!(
            !keys.contains(&"foreign_global_core") && !keys.contains(&"foreign_global_daily"),
            "foreign agents' durable global rows must remain outside the wrapper allowlist: {keys:?}"
        );
    }

    #[tokio::test]
    async fn get_filters_cross_agent_rows_by_attribution() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        // beta writes a row; alpha's wrapper must not see it via get().
        inner
            .store_with_agent(
                "beta-only",
                "secret",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, Vec::<String>::new());

        let hit = wrapper.get("beta-only").await.unwrap();
        assert!(
            hit.is_none(),
            "get must filter out rows attributed to non-allowlisted agents"
        );
    }

    #[tokio::test]
    async fn forget_refuses_to_delete_sibling_rows() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        // beta writes a row; alpha's wrapper has read access to beta
        // (via the allowlist) but must still refuse to forget the row.
        inner
            .store_with_agent(
                "beta-row",
                "v",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, vec![beta_uuid.clone()]);

        let err = wrapper
            .forget("beta-row")
            .await
            .expect_err("forget must refuse cross-agent delete even with read allowlist");
        assert!(
            err.to_string().contains("attributed to agent"),
            "expected sibling-attribution refusal, got: {err}"
        );
    }

    #[tokio::test]
    async fn list_filters_to_bound_and_allowlisted_agents() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta", "rogue"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];
        let rogue_uuid = &uuids[2];

        for (key, owner) in [("alpha-row", alpha_uuid), ("rogue-row", rogue_uuid)] {
            inner
                .store_with_agent(
                    key,
                    "v",
                    MemoryCategory::Core,
                    None,
                    None,
                    None,
                    Some(owner),
                )
                .await
                .unwrap();
        }

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, vec![beta_uuid.clone()]);

        let entries = wrapper.list(None, None).await.unwrap();
        assert!(entries.iter().any(|e| e.key == "alpha-row"));
        assert!(
            !entries.iter().any(|e| e.key == "rogue-row"),
            "list must drop rows attributed to non-allowlisted agents"
        );
    }

    #[tokio::test]
    async fn store_with_agent_refuses_foreign_agent_id() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "rogue"]).await;
        let alpha_uuid = &uuids[0];
        let rogue_uuid = &uuids[1];

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, Vec::<String>::new());

        let err = wrapper
            .store_with_agent(
                "k",
                "v",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(rogue_uuid),
            )
            .await
            .expect_err(
                "store_with_agent must refuse a foreign agent_id rather than silently override",
            );
        assert!(
            err.to_string().contains("foreign agent_id"),
            "expected foreign-agent refusal, got: {err}"
        );
    }

    #[tokio::test]
    async fn purge_namespace_is_refused() {
        let (_tmp, inner) = fresh_sqlite();
        let alpha = inner.ensure_agent_uuid("alpha").await.unwrap();
        let wrapper = AgentScopedMemory::new(as_dyn(inner), &alpha, Vec::<String>::new());

        let err = wrapper
            .purge_namespace("default")
            .await
            .expect_err("purge_namespace must be refused on a wrapper");
        assert!(
            err.to_string().contains("admin Memory handle"),
            "expected admin-only refusal, got: {err}"
        );
    }

    #[tokio::test]
    async fn purge_session_deletes_only_bound_agent_rows_in_that_session() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];

        inner
            .store_with_agent(
                "shared-key",
                "alpha other session",
                MemoryCategory::Core,
                Some("other-session"),
                None,
                None,
                Some(alpha_uuid),
            )
            .await
            .unwrap();
        inner
            .store_with_agent(
                "shared-key",
                "beta target session",
                MemoryCategory::Core,
                Some("target-session"),
                None,
                None,
                Some(beta_uuid),
            )
            .await
            .unwrap();
        inner
            .store_with_agent(
                "alpha-target",
                "alpha target session",
                MemoryCategory::Core,
                Some("target-session"),
                None,
                None,
                Some(alpha_uuid),
            )
            .await
            .unwrap();

        let wrapper =
            AgentScopedMemory::new(as_dyn(inner.clone()), alpha_uuid, vec![beta_uuid.clone()]);

        let purged = wrapper.purge_session("target-session").await.unwrap();
        assert_eq!(purged, 1, "only alpha's row in target-session is deleted");
        assert!(
            inner
                .get_for_agent("shared-key", alpha_uuid)
                .await
                .unwrap()
                .is_some(),
            "same-key alpha row in another session must survive"
        );
        assert!(
            inner
                .get_for_agent("shared-key", beta_uuid)
                .await
                .unwrap()
                .is_some(),
            "sibling row in target-session must survive"
        );
        assert!(
            inner
                .get_for_agent("alpha-target", alpha_uuid)
                .await
                .unwrap()
                .is_none(),
            "bound agent row in target-session must be deleted"
        );
    }

    #[tokio::test]
    async fn recall_for_agents_intersects_caller_allowlist_with_bound_allowlist() {
        let (_tmp, inner) = fresh_sqlite();
        let uuids = provision_agents(&inner, &["alpha", "beta", "rogue"]).await;
        let alpha_uuid = &uuids[0];
        let beta_uuid = &uuids[1];
        let rogue_uuid = &uuids[2];

        inner
            .store_with_agent(
                "rogue-key",
                "rogue-val",
                MemoryCategory::Core,
                None,
                None,
                None,
                Some(rogue_uuid),
            )
            .await
            .unwrap();

        let wrapper = AgentScopedMemory::new(as_dyn(inner), alpha_uuid, vec![beta_uuid.clone()]);

        // Caller asks for a rogue agent that is NOT on the wrapper's
        // bound allowlist. Intersection drops it, so the recall sees
        // no rogue rows.
        let hits = wrapper
            .recall_for_agents(&[rogue_uuid.as_str()], "rogue-key", 10, None, None, None)
            .await
            .unwrap();
        assert!(
            !hits.iter().any(|e| e.key == "rogue-key"),
            "caller allowlist must be intersected, not unioned"
        );
    }

    #[tokio::test]
    async fn export_compares_rfc3339_bounds_as_instants() {
        let (_tmp, inner) = fresh_sqlite();
        let alpha = inner.ensure_agent_uuid("alpha").await.unwrap();
        let wrapper = AgentScopedMemory::new(as_dyn(inner.clone()), &alpha, Vec::<String>::new());
        let rows = [
            ("inside", "2026-09-26T12:30:00+08:00"),       // 04:30Z
            ("previous_day", "2026-09-26T04:30:00+08:00"), // 2026-09-25T20:30Z
        ];
        for (key, created_at) in rows {
            wrapper
                .store(key, key, MemoryCategory::Core, None)
                .await
                .unwrap();
            inner
                .connection()
                .lock()
                .execute(
                    "UPDATE memories SET created_at = ?1 WHERE key = ?2",
                    rusqlite::params![created_at, key],
                )
                .unwrap();
        }

        let filter = ExportFilter {
            since: Some("2026-09-26T04:00:00Z".into()),
            until: Some("2026-09-26T05:00:00Z".into()),
            ..Default::default()
        };
        let keys: Vec<_> = wrapper
            .export(&filter)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.key)
            .collect();
        assert_eq!(keys, ["inside"]);
    }

    #[tokio::test]
    async fn unattributed_entries_fail_closed_across_recall_get_list_and_count() {
        struct UnattributedBackend {
            entries: Vec<MemoryEntry>,
        }

        impl zeroclaw_api::attribution::Attributable for UnattributedBackend {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Memory(zeroclaw_api::attribution::MemoryKind::None)
            }

            fn alias(&self) -> &str {
                "stub-unattributed"
            }
        }

        #[async_trait]
        impl Memory for UnattributedBackend {
            fn name(&self) -> &str {
                "stub-unattributed"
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

            async fn recall(
                &self,
                _query: &str,
                _limit: usize,
                _session_id: Option<&str>,
                _since: Option<&str>,
                _until: Option<&str>,
            ) -> Result<Vec<MemoryEntry>> {
                Ok(self.entries.clone())
            }

            async fn recall_for_agents(
                &self,
                _allowed_agent_ids: &[&str],
                _query: &str,
                _limit: usize,
                _session_id: Option<&str>,
                _since: Option<&str>,
                _until: Option<&str>,
            ) -> Result<Vec<MemoryEntry>> {
                Ok(self.entries.clone())
            }

            async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
                Ok(self.entries.iter().find(|e| e.key == key).cloned())
            }

            async fn get_for_agent(
                &self,
                key: &str,
                _agent_id: &str,
            ) -> Result<Option<MemoryEntry>> {
                Ok(self.entries.iter().find(|e| e.key == key).cloned())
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
        }

        let make_entry = |id: &str, key: &str, agent_id: Option<&str>| MemoryEntry {
            id: id.to_string(),
            key: key.to_string(),
            content: format!("content for {key}"),
            category: MemoryCategory::Core,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            session_id: None,
            score: Some(1.0),
            namespace: "default".to_string(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            principal_id: None,
            agent_id: agent_id.map(str::to_string),
            agent_alias: None,
        };

        let backend = Arc::new(UnattributedBackend {
            entries: vec![
                make_entry("1", "unattributed-secret", None),
                make_entry("2", "alpha-own", Some("alpha-uuid")),
                make_entry("3", "other-agent-secret", Some("gamma-uuid")),
            ],
        });

        let wrapper = AgentScopedMemory::new(backend, "alpha-uuid", vec![]);

        let recalled = wrapper
            .recall("content", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].key, "alpha-own");

        let recalled_for = wrapper
            .recall_for_agents(&["alpha-uuid"], "content", 10, None, None, None)
            .await
            .unwrap();
        assert_eq!(recalled_for.len(), 1);
        assert_eq!(recalled_for[0].key, "alpha-own");

        assert!(
            wrapper.get("unattributed-secret").await.unwrap().is_none(),
            "get must not surface unattributed rows"
        );
        assert!(
            wrapper.get("alpha-own").await.unwrap().is_some(),
            "get must still surface bound agent's attributed row"
        );

        let listed = wrapper.list(None, None).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "alpha-own");

        assert_eq!(wrapper.count().await.unwrap(), 1);
    }
}

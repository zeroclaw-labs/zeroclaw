use super::traits::{Memory, MemoryCategory, MemoryEntry, is_recent_recall_query};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::OnceCell;
use uuid::Uuid;
use zeroclaw_api::embedding::EmbeddingProvider;
use zeroclaw_api::session_keys::sanitize_session_key;

// Fixed prompt-only limits also bound scanner overfetch. No archive API change.
const PROMPT_PAGE_POINTS: usize = 64;
const PROMPT_MAX_PAGES: usize = 16;
const PROMPT_PAGE_BYTES: usize = 1024 * 1024;

/// Qdrant vector database memory backend.
/// Uses Qdrant's REST API for vector storage and semantic search.
/// Requires an embedding model_provider for converting text to vectors.
pub struct QdrantMemory {
    alias: String,
    client: reqwest::Client,
    base_url: String,
    collection: String,
    api_key: Option<String>,
    // Behind an `RwLock` so `config/set` can hot-swap the embedder on a
    // long-lived handle after a provider-profile change Reads snapshot
    // the `Arc` and drop the guard before any `.await`.
    embedder: RwLock<Arc<dyn EmbeddingProvider>>,
    /// Tracks whether collection has been initialized (lazy init for sync factory).
    initialized: OnceCell<()>,
    /// Prepended to a recall query, never to stored content, before embedding.
    query_prefix: Option<String>,
}

impl QdrantMemory {
    /// Prompt recall is intentionally incomplete past 1,024 raw points / 16
    /// pages / 16 MiB / 5 seconds. Keep eligible partial results on a later
    /// failure; never retry embedding or scan an entire archive to fill a quota.
    /// Search uses ranked offsets; recent/empty-vector fallback uses scroll
    /// continuations (point-id order, as in ordinary recall, not newest-first).
    async fn recall_prompt_candidates(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        tokio::time::timeout_at(deadline, self.ensure_initialized()).await??;
        let embedding = if is_recent_recall_query(query) {
            Vec::new()
        } else {
            // Same query instruction as ordinary recall, embedded once for all pages.
            let embedder = self.embedder.read().clone();
            let text = crate::embeddings::query_embedding_text(self.query_prefix.as_deref(), query);
            tokio::time::timeout_at(deadline, embedder.embed_one(&text)).await??
        };
        let search = !embedding.is_empty();
        let endpoint = if search { "search" } else { "scroll" };
        let mut must = Vec::new();
        if let Some(sid) = session_id {
            must.push(serde_json::json!({"key": "session_id", "match": {"value": sid}}));
        }
        // Empty allowlist retains the existing unscoped meaning.
        if !allowed_agent_ids.is_empty() {
            must.push(serde_json::json!({"key": "agent_id", "match": {"any": allowed_agent_ids}}));
        }
        let mut body = serde_json::json!({"limit": PROMPT_PAGE_POINTS, "with_payload": true});
        if !must.is_empty() {
            body["filter"] = serde_json::json!({"must": must});
        }
        if search {
            body["vector"] = serde_json::json!(embedding);
            body["offset"] = serde_json::json!(0);
        }
        let mut entries = Vec::new();
        let mut ids = HashSet::new();
        let mut cursors = HashSet::new();
        let mut raw_seen = 0;
        for _ in 0..PROMPT_MAX_PAGES {
            let page =
                match tokio::time::timeout_at(deadline, self.prompt_page(endpoint, &body)).await {
                    Ok(Ok(page)) => page,
                    result => {
                        // A failed first page remains an error. A later failure
                        // must not discard useful, already scope-filtered facts.
                        if !entries.is_empty() {
                            return Ok(entries);
                        }
                        return match result {
                            Ok(Err(error)) => Err(error),
                            Err(error) => Err(error.into()),
                            Ok(Ok(_)) => unreachable!(),
                        };
                    }
                };
            let points = if search {
                page.get("result")
            } else {
                page.pointer("/result/points")
            }
            .and_then(serde_json::Value::as_array);
            let Some(points) = points else {
                if !entries.is_empty() {
                    return Ok(entries);
                }
                anyhow::bail!("invalid Qdrant prompt page");
            };
            // Count raw points BEFORE decoding/filtering. A malformed payload
            // is not evidence of exhaustion and must still advance the offset.
            if points.len() > PROMPT_PAGE_POINTS {
                if !entries.is_empty() {
                    return Ok(entries);
                }
                anyhow::bail!("Qdrant prompt page exceeds point budget");
            }
            raw_seen += points.len();
            for point in points {
                let Some(entry) = Self::prompt_entry(point, search) else {
                    continue;
                };
                if !crate::is_user_autosave_key(&entry.key) && ids.insert(entry.id.clone()) {
                    entries.push(entry);
                    if entries.len() >= limit {
                        return Ok(entries);
                    }
                }
            }
            if search {
                if points.len() < PROMPT_PAGE_POINTS {
                    break;
                }
                body["offset"] = serde_json::json!(raw_seen);
            } else {
                let Some(next) = page
                    .pointer("/result/next_page_offset")
                    .filter(|v| !v.is_null())
                else {
                    break;
                };
                if !(next.is_string() || next.is_u64()) || !cursors.insert(next.to_string()) {
                    break;
                }
                body["offset"] = next.clone();
            }
        }
        Ok(entries)
    }

    /// Bound bytes before JSON decoding (without reading error response bodies); the caller
    /// applies one shared deadline across initialization, embedding and pages.
    async fn prompt_page(
        &self,
        endpoint: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut response = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/{endpoint}", self.collection),
            )
            .json(body)
            .send()
            .await?;
        response.error_for_status_ref()?;
        if response
            .content_length()
            .is_some_and(|n| n > PROMPT_PAGE_BYTES as u64)
        {
            anyhow::bail!("Qdrant prompt page exceeds byte budget");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > PROMPT_PAGE_BYTES - bytes.len() {
                anyhow::bail!("Qdrant prompt page exceeds byte budget");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn prompt_entry(point: &serde_json::Value, search: bool) -> Option<MemoryEntry> {
        let payload: MemoryPayload = serde_json::from_value(point.get("payload")?.clone()).ok()?;
        let id = match point.get("id")? {
            serde_json::Value::String(id) => id.clone(),
            serde_json::Value::Number(id) => id.to_string(),
            _ => return None,
        };
        let score = if search {
            Some(point.get("score")?.as_f64()?)
        } else {
            None
        };
        Some(MemoryEntry {
            id,
            key: payload.key,
            content: payload.content,
            category: Self::parse_category(&payload.category),
            timestamp: payload.timestamp,
            session_id: payload.session_id,
            score,
            namespace: "default".into(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            principal_id: None,
            agent_alias: payload.agent_id.clone(),
            agent_id: payload.agent_id,
        })
    }

    fn add_time_range_filter(
        must: &mut Vec<serde_json::Value>,
        since: Option<&str>,
        until: Option<&str>,
    ) {
        let mut range = serde_json::Map::new();
        if let Some(value) = since {
            range.insert("gte".into(), serde_json::Value::String(value.into()));
        }
        if let Some(value) = until {
            range.insert("lte".into(), serde_json::Value::String(value.into()));
        }
        if !range.is_empty() {
            must.push(serde_json::json!({
                "key": "timestamp",
                "range": range,
            }));
        }
    }

    pub async fn new(
        alias: &str,
        url: &str,
        collection: &str,
        api_key: Option<String>,
        embedder: Arc<dyn EmbeddingProvider>,
    ) -> Result<Self> {
        let mem = Self::new_lazy(alias, url, collection, api_key, embedder);

        // Ensure collection exists with correct schema
        mem.ensure_collection().await?;
        if mem.embedder.read().dimensions() > 0 {
            mem.migrate_session_ids_to_sanitized().await?;
            zeroclaw_config::schema::v2::migrate_qdrant_collection_to_v3(
                &mem.client,
                &mem.base_url,
                &mem.collection,
                mem.api_key.as_deref(),
            )
            .await?;
        }
        mem.initialized.set(()).ok();

        Ok(mem)
    }

    /// Create a Qdrant memory backend with lazy initialization.
    /// Collection will be created on first operation. Use this when calling
    /// from a synchronous context (e.g., the memory factory).
    pub fn new_lazy(
        alias: &str,
        url: &str,
        collection: &str,
        api_key: Option<String>,
        embedder: Arc<dyn EmbeddingProvider>,
    ) -> Self {
        let base_url = url.trim_end_matches('/').to_string();
        let client = zeroclaw_config::schema::build_runtime_proxy_client("memory.qdrant");

        Self {
            alias: alias.to_string(),
            client,
            base_url,
            collection: collection.to_string(),
            api_key,
            embedder: RwLock::new(embedder),
            initialized: OnceCell::new(),
            query_prefix: None,
        }
    }

    /// Embed recall queries with `prefix` in front, for instruction-tuned
    /// embedding models that expect the query side to carry an instruction.
    /// Stored content is embedded unchanged.
    #[must_use]
    pub fn with_query_prefix(mut self, prefix: Option<String>) -> Self {
        self.query_prefix = prefix.filter(|prefix| !prefix.is_empty());
        self
    }

    /// Replace the live embedder in place Existing `Arc<dyn Memory>`
    /// holders observe the new embedder on their next embed without the handle
    /// being rebuilt. Shared by the `refresh_embedder` hook and tests.
    pub(crate) fn swap_embedder(&self, embedder: Arc<dyn EmbeddingProvider>) {
        *self.embedder.write() = embedder;
    }

    /// Dimensions of the currently-installed embedder (0 = Noop / no vectors).
    /// Cheap read-only diagnostic; lets callers confirm a live embedder refresh
    /// took effect after a `config/set` provider-profile change
    pub fn embedder_dimensions(&self) -> usize {
        self.embedder.read().dimensions()
    }

    /// Ensure the collection is initialized (called lazily on first operation).
    async fn ensure_initialized(&self) -> Result<()> {
        self.initialized
            .get_or_try_init(|| async {
                self.ensure_collection().await?;
                if self.embedder.read().dimensions() > 0 {
                    self.migrate_session_ids_to_sanitized().await?;
                    zeroclaw_config::schema::v2::migrate_qdrant_collection_to_v3(
                        &self.client,
                        &self.base_url,
                        &self.collection,
                        self.api_key.as_deref(),
                    )
                    .await?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.client.request(method, &url);

        if let Some(ref key) = self.api_key {
            req = req.header("api-key", key);
        }

        req.header("Content-Type", "application/json")
    }

    async fn list_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.ensure_initialized().await?;

        let mut must_conditions: Vec<serde_json::Value> = Vec::new();
        if let Some(cat) = category {
            must_conditions.push(serde_json::json!({
                "key": "category",
                "match": { "value": Self::category_to_str(cat) }
            }));
        }
        if let Some(sid) = session_id {
            must_conditions.push(serde_json::json!({
                "key": "session_id",
                "match": { "value": sid }
            }));
        }
        must_conditions.push(serde_json::json!({
            "key": "agent_id",
            "match": { "any": allowed_agent_ids }
        }));

        let scroll_body = serde_json::json!({
            "limit": 1000,
            "with_payload": true,
            "filter": { "must": must_conditions }
        });

        let points = self
            .scroll_all(scroll_body, "failed to scroll Qdrant for allowed agent set")
            .await?;

        let entries = points
            .into_iter()
            .filter_map(|point| {
                let payload = point.payload?;
                let id = match &point.id {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return None,
                };

                Some(MemoryEntry {
                    principal_id: None,
                    id,
                    key: payload.key,
                    content: payload.content,
                    category: Self::parse_category(&payload.category),
                    timestamp: payload.timestamp,
                    session_id: payload.session_id,
                    score: None,
                    namespace: "default".into(),
                    importance: None,
                    superseded_by: None,
                    kind: None,
                    pinned: false,
                    tenant_id: None,
                    agent_alias: payload.agent_id.clone(),
                    agent_id: payload.agent_id,
                })
            })
            .collect();

        Ok(entries)
    }

    async fn scroll_all(
        &self,
        mut scroll_body: serde_json::Value,
        context: &'static str,
    ) -> Result<Vec<QdrantPoint>> {
        let mut points = Vec::new();

        loop {
            let page = self.scroll_page(&scroll_body, context).await?;
            points.extend(page.result.points);

            match page.result.next_page_offset {
                Some(offset) if !offset.is_null() => scroll_body["offset"] = offset,
                _ => break,
            }
        }

        Ok(points)
    }

    async fn scroll_page(
        &self,
        scroll_body: &serde_json::Value,
        context: &'static str,
    ) -> Result<QdrantScrollResult> {
        let resp = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/scroll", self.collection),
            )
            .json(scroll_body)
            .send()
            .await
            .context(context)?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant scroll failed ({status}): {text}");
        }

        Ok(resp.json().await?)
    }

    async fn list_limited(
        &self,
        allowed_agent_ids: Option<&[&str]>,
        session_id: Option<&str>,
        limit: usize,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        self.ensure_initialized().await?;

        let mut must_conditions: Vec<serde_json::Value> = Vec::new();
        if let Some(sid) = session_id {
            must_conditions.push(serde_json::json!({
                "key": "session_id",
                "match": { "value": sid }
            }));
        }
        if let Some(agent_ids) = allowed_agent_ids {
            must_conditions.push(serde_json::json!({
                "key": "agent_id",
                "match": { "any": agent_ids }
            }));
        }

        let page_limit = limit.min(1000);
        let mut scroll_body = serde_json::json!({
            "limit": page_limit,
            "with_payload": true
        });
        if !must_conditions.is_empty() {
            scroll_body["filter"] = serde_json::json!({ "must": must_conditions });
        }

        let mut entries = Vec::with_capacity(page_limit);
        loop {
            let page = self
                .scroll_page(&scroll_body, "failed to scroll Qdrant for bounded recall")
                .await?;

            for point in page.result.points {
                let Some(payload) = point.payload else {
                    continue;
                };
                let id = match point.id {
                    serde_json::Value::String(id) => id,
                    serde_json::Value::Number(id) => id.to_string(),
                    _ => continue,
                };
                let timestamp = payload.timestamp.clone();
                if !crate::timestamp_in_range(&timestamp, since, until) {
                    continue;
                }

                entries.push(MemoryEntry {
                    id,
                    key: payload.key,
                    content: payload.content,
                    category: Self::parse_category(&payload.category),
                    timestamp,
                    session_id: payload.session_id,
                    score: None,
                    namespace: "default".into(),
                    importance: None,
                    superseded_by: None,
                    kind: None,
                    pinned: false,
                    tenant_id: None,
                    principal_id: None,
                    agent_alias: payload.agent_id.clone(),
                    agent_id: payload.agent_id,
                });

                if entries.len() >= limit {
                    return Ok(entries);
                }
            }

            match page.result.next_page_offset {
                Some(offset) if !offset.is_null() => scroll_body["offset"] = offset,
                _ => return Ok(entries),
            }
        }
    }

    async fn list_for_agents_limited(
        &self,
        allowed_agent_ids: &[&str],
        session_id: Option<&str>,
        limit: usize,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.list_limited(Some(allowed_agent_ids), session_id, limit, since, until)
            .await
    }

    async fn ensure_collection(&self) -> Result<()> {
        let dims = self.embedder.read().dimensions();
        if dims == 0 {
            // Noop embedder — skip vector collection setup
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Qdrant memory using noop embedder (0 dimensions); vector search disabled"
            );
            return Ok(());
        }

        // Check if collection exists
        let resp = self
            .request(
                reqwest::Method::GET,
                &format!("/collections/{}", self.collection),
            )
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                // Collection exists
                return Ok(());
            }
            Ok(r) if r.status().as_u16() == 404 => {
                // Collection doesn't exist, create it
            }
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                anyhow::bail!("Qdrant collection check failed ({status}): {text}");
            }
            Err(e) => {
                anyhow::bail!("Qdrant connection failed: {e}");
            }
        }

        // Create collection with vector config
        let create_body = serde_json::json!({
            "vectors": {
                "size": dims,
                "distance": "Cosine"
            }
        });

        let resp = self
            .request(
                reqwest::Method::PUT,
                &format!("/collections/{}", self.collection),
            )
            .json(&create_body)
            .send()
            .await
            .context("failed to create Qdrant collection")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant collection creation failed ({status}): {text}");
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Created Qdrant collection '{}' with {} dimensions",
                self.collection, dims
            )
        );

        Ok(())
    }

    async fn migrate_session_ids_to_sanitized(&self) -> Result<()> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut next_offset: Option<serde_json::Value> = None;

        loop {
            let mut scroll_body = serde_json::json!({
                "limit": 1000,
                "with_payload": true,
                "with_vector": false,
            });
            if let Some(ref offset) = next_offset {
                scroll_body["offset"] = offset.clone();
            }

            let resp = self
                .request(
                    reqwest::Method::POST,
                    &format!("/collections/{}/points/scroll", self.collection),
                )
                .json(&scroll_body)
                .send()
                .await
                .context("failed to scroll Qdrant for session_id migration")?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                anyhow::bail!("Qdrant scroll failed during migration ({status}): {text}");
            }

            let page: QdrantScrollResult = resp.json().await?;
            for point in &page.result.points {
                if let Some(ref payload) = point.payload
                    && let Some(ref sid) = payload.session_id
                {
                    seen.insert(sid.clone());
                }
            }

            match page.result.next_page_offset {
                Some(offset) if !offset.is_null() => next_offset = Some(offset),
                _ => break,
            }
        }

        let mut rewritten = 0usize;
        for old in &seen {
            let new = sanitize_session_key(old);
            if new == *old {
                continue;
            }

            let body = serde_json::json!({
                "payload": { "session_id": new },
                "filter": {
                    "must": [{
                        "key": "session_id",
                        "match": { "value": old }
                    }]
                }
            });

            let resp = self
                .request(
                    reqwest::Method::POST,
                    &format!("/collections/{}/points/payload", self.collection),
                )
                .query(&[("wait", "true")])
                .json(&body)
                .send()
                .await
                .context("failed to set payload during Qdrant session_id migration")?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                anyhow::bail!("Qdrant set payload failed during migration ({status}): {text}");
            }

            rewritten += 1;
        }

        if rewritten > 0 {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(
                        ::serde_json::json!({"rewritten": rewritten, "collection": self.collection})
                    ),
                "Normalized session_id payload values in Qdrant collection to sanitized form"
            );
        }

        Ok(())
    }

    fn category_to_str(category: &MemoryCategory) -> String {
        match category {
            MemoryCategory::Core => "core".to_string(),
            MemoryCategory::Daily => "daily".to_string(),
            MemoryCategory::Conversation => "conversation".to_string(),
            MemoryCategory::Custom(name) => name.clone(),
        }
    }

    fn parse_category(value: &str) -> MemoryCategory {
        match value {
            "core" => MemoryCategory::Core,
            "daily" => MemoryCategory::Daily,
            "conversation" => MemoryCategory::Conversation,
            other => MemoryCategory::Custom(other.to_string()),
        }
    }

    /// Build a Qdrant `must` payload filter from `(field, value)` pairs.
    fn must_filter(fields: &[(&str, &str)]) -> serde_json::Value {
        let must: Vec<serde_json::Value> = fields
            .iter()
            .map(|(field, value)| serde_json::json!({"key": field, "match": {"value": value}}))
            .collect();
        serde_json::json!({"must": must})
    }

    /// Scroll for the newest point matching every `(field, value)` filter
    /// pair, decoded into a `MemoryEntry`. Returns `None` when nothing
    /// matches. Overlapping stores to one key can leave more than one
    /// point until the next store cleans up; the latest write wins.
    async fn scroll_first_matching(&self, fields: &[(&str, &str)]) -> Result<Option<MemoryEntry>> {
        self.ensure_initialized().await?;

        let scroll_body = serde_json::json!({
            "filter": Self::must_filter(fields),
            "limit": 256,
            "with_payload": true,
        });
        let points = self
            .scroll_all(scroll_body, "failed to scroll Qdrant")
            .await?;

        let written_at = |point: &QdrantPoint| {
            point
                .payload
                .as_ref()
                .and_then(|p| chrono::DateTime::parse_from_rfc3339(&p.timestamp).ok())
        };
        let mut newest: Option<QdrantPoint> = None;
        for point in points {
            if newest
                .as_ref()
                .is_none_or(|best| written_at(&point) > written_at(best))
            {
                newest = Some(point);
            }
        }
        let entry = newest.and_then(|point| {
            let payload = point.payload?;
            let id = match &point.id {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => return None,
            };
            Some(MemoryEntry {
                principal_id: None,
                id,
                key: payload.key,
                content: payload.content,
                category: Self::parse_category(&payload.category),
                timestamp: payload.timestamp,
                session_id: payload.session_id,
                score: None,
                namespace: "default".into(),
                importance: None,
                superseded_by: None,
                kind: None,
                pinned: false,
                tenant_id: None,
                agent_alias: payload.agent_id.clone(),
                agent_id: payload.agent_id,
            })
        });
        Ok(entry)
    }

    /// Delete every point matching every `(field, value)` filter pair.
    /// Qdrant's delete response does not expose a per-call match count,
    /// so this returns `true` on success regardless of how many points
    /// were touched.
    async fn delete_points_matching(&self, fields: &[(&str, &str)]) -> Result<bool> {
        self.ensure_initialized().await?;

        let delete_body = serde_json::json!({"filter": Self::must_filter(fields)});
        let resp = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/delete", self.collection),
            )
            .query(&[("wait", "true")])
            .json(&delete_body)
            .send()
            .await
            .context("failed to delete from Qdrant")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant delete failed ({status}): {text}");
        }

        Ok(true)
    }

    /// IDs of every point matching every `(field, value)` filter pair.
    async fn point_ids_matching(&self, fields: &[(&str, &str)]) -> Result<Vec<serde_json::Value>> {
        self.ensure_initialized().await?;

        let mut ids = Vec::new();
        let mut next_offset: Option<serde_json::Value> = None;
        loop {
            let mut scroll_body = serde_json::json!({
                "filter": Self::must_filter(fields),
                "limit": 256,
                "with_payload": false,
                "with_vector": false,
            });
            if let Some(ref offset) = next_offset {
                scroll_body["offset"] = offset.clone();
            }

            let resp = self
                .request(
                    reqwest::Method::POST,
                    &format!("/collections/{}/points/scroll", self.collection),
                )
                .json(&scroll_body)
                .send()
                .await
                .context("failed to scroll Qdrant")?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                anyhow::bail!("Qdrant scroll failed ({status}): {text}");
            }

            let page: QdrantScrollResult = resp.json().await?;
            ids.extend(page.result.points.into_iter().map(|point| point.id));

            match page.result.next_page_offset {
                Some(offset) if !offset.is_null() => next_offset = Some(offset),
                _ => break,
            }
        }
        Ok(ids)
    }

    /// Delete the points with the given IDs. A no-op for an empty list.
    async fn delete_point_ids(&self, ids: &[serde_json::Value]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.ensure_initialized().await?;

        let resp = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/delete", self.collection),
            )
            .query(&[("wait", "true")])
            .json(&serde_json::json!({"points": ids}))
            .send()
            .await
            .context("failed to delete from Qdrant")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant delete failed ({status}): {text}");
        }

        Ok(())
    }
}

/// Qdrant point payload structure
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MemoryPayload {
    key: String,
    content: String,
    category: String,
    timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
}

/// Qdrant search result
#[derive(Debug, Deserialize)]
struct QdrantSearchResult {
    result: Vec<QdrantScoredPoint>,
}

#[derive(Debug, Deserialize)]
struct QdrantScoredPoint {
    id: serde_json::Value,
    score: f64,
    payload: Option<MemoryPayload>,
}

/// Qdrant scroll result
#[derive(Debug, Deserialize)]
struct QdrantScrollResult {
    result: QdrantScrollPoints,
}

#[derive(Debug, Deserialize)]
struct QdrantScrollPoints {
    points: Vec<QdrantPoint>,
    #[serde(default)]
    next_page_offset: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct QdrantPoint {
    id: serde_json::Value,
    payload: Option<MemoryPayload>,
}

#[async_trait]
impl Memory for QdrantMemory {
    fn name(&self) -> &str {
        "qdrant"
    }

    fn refresh_embedder(
        &self,
        model_provider: &str,
        api_key: Option<&str>,
        model: &str,
        dimensions: usize,
    ) {
        // Rebuild from the freshly-resolved settings and swap in place. The
        // Qdrant collection was created for the old vector dimensions; a
        // dimension change still needs a manual reindex/collection rebuild, but
        // the live handle no longer embeds against a stale endpoint/key
        let embedder: Arc<dyn EmbeddingProvider> =
            Arc::from(zeroclaw_providers::embedding::create_embedding_provider(
                model_provider,
                api_key,
                model,
                dimensions,
            ));
        self.swap_embedder(embedder);
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.store_with_agent(key, content, category, session_id, None, None, None)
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
        if is_recent_recall_query(query) {
            return self
                .list_limited(None, session_id, limit, since, until)
                .await;
        }

        self.ensure_initialized().await?;

        // Generate embedding for the query
        let embedder = self.embedder.read().clone();
        let embedding = embedder
            .embed_one(&crate::embeddings::query_embedding_text(
                self.query_prefix.as_deref(),
                query,
            ))
            .await?;

        if embedding.is_empty() {
            // Fallback to listing if embeddings aren't available
            return self
                .list_limited(None, session_id, limit, since, until)
                .await;
        }

        // Build filter for session_id if provided
        let mut must = Vec::new();
        if let Some(sid) = session_id {
            must.push(serde_json::json!({
                "key": "session_id",
                "match": { "value": sid }
            }));
        }
        Self::add_time_range_filter(&mut must, since, until);

        let mut search_body = serde_json::json!({
            "vector": embedding,
            "limit": limit,
            "with_payload": true
        });

        if !must.is_empty() {
            search_body["filter"] = serde_json::json!({ "must": must });
        }

        let resp = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/search", self.collection),
            )
            .json(&search_body)
            .send()
            .await
            .context("failed to search Qdrant")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant search failed ({status}): {text}");
        }

        let result: QdrantSearchResult = resp.json().await?;

        let mut entries: Vec<MemoryEntry> = result
            .result
            .into_iter()
            .filter_map(|point| {
                let payload = point.payload?;
                let id = match &point.id {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return None,
                };

                Some(MemoryEntry {
                    principal_id: None,
                    id,
                    key: payload.key,
                    content: payload.content,
                    category: Self::parse_category(&payload.category),
                    timestamp: payload.timestamp,
                    session_id: payload.session_id,
                    score: Some(point.score),
                    namespace: "default".into(),
                    importance: None,
                    superseded_by: None,
                    kind: None,
                    pinned: false,
                    tenant_id: None,
                    agent_alias: payload.agent_id.clone(),
                    agent_id: payload.agent_id,
                })
            })
            .collect();

        entries.retain(|entry| crate::timestamp_in_range(&entry.timestamp, since, until));

        Ok(entries)
    }

    async fn recall_for_prompt(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_prompt_candidates(&[], query, limit, session_id)
            .await
    }

    async fn recall_for_prompt_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_prompt_candidates(allowed_agent_ids, query, limit, session_id)
            .await
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        self.scroll_first_matching(&[("key", key)]).await
    }

    async fn get_for_agent(&self, key: &str, agent_id: &str) -> Result<Option<MemoryEntry>> {
        self.scroll_first_matching(&[("key", key), ("agent_id", agent_id)])
            .await
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        self.ensure_initialized().await?;

        // Build filter conditions
        let mut must_conditions = Vec::new();

        if let Some(cat) = category {
            must_conditions.push(serde_json::json!({
                "key": "category",
                "match": { "value": Self::category_to_str(cat) }
            }));
        }

        if let Some(sid) = session_id {
            must_conditions.push(serde_json::json!({
                "key": "session_id",
                "match": { "value": sid }
            }));
        }

        let mut scroll_body = serde_json::json!({
            "limit": 1000,
            "with_payload": true
        });

        if !must_conditions.is_empty() {
            scroll_body["filter"] = serde_json::json!({ "must": must_conditions });
        }

        let points = self
            .scroll_all(scroll_body, "failed to scroll Qdrant")
            .await?;

        let entries = points
            .into_iter()
            .filter_map(|point| {
                let payload = point.payload?;
                let id = match &point.id {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return None,
                };

                Some(MemoryEntry {
                    principal_id: None,
                    id,
                    key: payload.key,
                    content: payload.content,
                    category: Self::parse_category(&payload.category),
                    timestamp: payload.timestamp,
                    session_id: payload.session_id,
                    score: None,
                    namespace: "default".into(),
                    importance: None,
                    superseded_by: None,
                    kind: None,
                    pinned: false,
                    tenant_id: None,
                    agent_alias: payload.agent_id.clone(),
                    agent_id: payload.agent_id,
                })
            })
            .collect();

        Ok(entries)
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        self.delete_points_matching(&[("key", key)]).await
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> Result<bool> {
        // Qdrant's delete response does not expose a match count, so
        // probe for a matching point first. Returning `false` when
        // nothing exists keeps the bool meaningful for callers (absent
        // and deleted are distinguishable).
        if self
            .scroll_first_matching(&[("key", key), ("agent_id", agent_id)])
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.delete_points_matching(&[("key", key), ("agent_id", agent_id)])
            .await
    }

    async fn purge_session_for_agent(&self, session_id: &str, agent_id: &str) -> Result<usize> {
        let matches = self
            .list(None, Some(session_id))
            .await?
            .into_iter()
            .filter(|entry| entry.agent_id.as_deref() == Some(agent_id))
            .count();
        if matches == 0 {
            return Ok(0);
        }
        self.delete_points_matching(&[("session_id", session_id), ("agent_id", agent_id)])
            .await?;
        Ok(matches)
    }

    async fn purge_agent(&self, agent_alias: &str) -> Result<usize> {
        // Qdrant stores the agent alias in the `agent_id` payload field.
        let matches = self
            .list_for_agents(&[agent_alias], None, None)
            .await?
            .len();
        if matches == 0 {
            return Ok(0);
        }
        self.delete_points_matching(&[("agent_id", agent_alias)])
            .await?;
        Ok(matches)
    }

    async fn export_agent(&self, agent_alias: &str) -> Result<Vec<MemoryEntry>> {
        self.list_for_agents(&[agent_alias], None, None).await
    }

    async fn rename_agent(&self, from: &str, to: &str) -> Result<usize> {
        // Qdrant keys memory points by the agent alias in the `agent_id`
        // payload field (no UUID indirection), so rename rewrites that field on
        // every matching point via set-payload-by-filter (mirrors the
        // `session_id` migration path). Returns the count of points re-pointed.
        self.ensure_initialized().await?;
        let matches = self.list_for_agents(&[from], None, None).await?.len();
        if matches == 0 {
            return Ok(0);
        }
        let body = serde_json::json!({
            "payload": { "agent_id": to },
            "filter": Self::must_filter(&[("agent_id", from)]),
        });
        let resp = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/payload", self.collection),
            )
            .query(&[("wait", "true")])
            .json(&body)
            .send()
            .await
            .context("failed to set payload during Qdrant agent rename")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant set payload failed during agent rename ({status}): {text}");
        }
        Ok(matches)
    }

    async fn count_agent(&self, agent_alias: &str) -> Result<usize> {
        // Qdrant keys memory points by the alias in the `agent_id` payload field,
        // so `rename_agent` re-points exactly the points `list_for_agents` returns;
        // residue is that match count.
        Ok(self
            .list_for_agents(&[agent_alias], None, None)
            .await?
            .len())
    }

    async fn count(&self) -> Result<usize> {
        self.ensure_initialized().await?;

        let resp = self
            .request(
                reqwest::Method::GET,
                &format!("/collections/{}", self.collection),
            )
            .send()
            .await
            .context("failed to get Qdrant collection info")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant collection info failed ({status}): {text}");
        }

        let json: serde_json::Value = resp.json().await?;

        let count = json
            .get("result")
            .and_then(|r| r.get("points_count"))
            .and_then(|c| c.as_u64())
            .unwrap_or(0);

        let count =
            usize::try_from(count).context("Qdrant returned a points count that exceeds usize")?;
        Ok(count)
    }

    async fn health_check(&self) -> bool {
        let resp = self.request(reqwest::Method::GET, "/").send().await;

        matches!(resp, Ok(r) if r.status().is_success())
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        _namespace: Option<&str>,
        _importance: Option<f64>,
        agent_id: Option<&str>,
    ) -> Result<()> {
        self.ensure_initialized().await?;

        let combined_text = format!("{}\n{}", key, content);
        let embedder = self.embedder.read().clone();
        let embedding = embedder.embed_one(&combined_text).await?;
        if embedding.is_empty() {
            anyhow::bail!("Qdrant requires non-zero dimensional embeddings");
        }

        let id = Uuid::new_v4().to_string();
        let timestamp = Utc::now().to_rfc3339();

        let resolved_agent_id = agent_id.unwrap_or("default").to_string();
        let payload = MemoryPayload {
            key: key.to_string(),
            content: content.to_string(),
            category: Self::category_to_str(&category),
            timestamp,
            session_id: session_id.map(str::to_string),
            agent_id: Some(resolved_agent_id.clone()),
        };

        let replaced = self
            .point_ids_matching(&[("key", key), ("agent_id", resolved_agent_id.as_str())])
            .await?;

        let upsert_body = serde_json::json!({
            "points": [{
                "id": id,
                "vector": embedding,
                "payload": payload
            }]
        });

        let resp = self
            .request(
                reqwest::Method::PUT,
                &format!("/collections/{}/points", self.collection),
            )
            .query(&[("wait", "true")])
            .json(&upsert_body)
            .send()
            .await
            .context("failed to upsert point to Qdrant")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant upsert failed ({status}): {text}");
        }

        // Drop the points this write replaces only once it has landed, so a
        // rejected upsert leaves the previous note readable under its key.
        // Only the points seen before the upsert are removed: a concurrent
        // write to the same key cannot have its new point deleted here.
        self.delete_point_ids(&replaced)
            .await
            .context("qdrant cleanup of replaced points failed")?;

        Ok(())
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
        // Empty allowlist = no agent filter (matches the wrapper's
        // semantics; see the SQL backends).
        if allowed_agent_ids.is_empty() {
            return self.recall(query, limit, session_id, since, until).await;
        }

        // Recent/time-only branch: scroll with a payload `must` filter
        // on `agent_id` so unattributed points never reach the caller.
        if is_recent_recall_query(query) {
            return self
                .list_for_agents_limited(allowed_agent_ids, session_id, limit, since, until)
                .await;
        }

        self.ensure_initialized().await?;

        let embedder = self.embedder.read().clone();
        let embedding = embedder
            .embed_one(&crate::embeddings::query_embedding_text(
                self.query_prefix.as_deref(),
                query,
            ))
            .await?;
        if embedding.is_empty() {
            // No embedding available: fall back to listing under the
            // allowlist. Same surface as `recall`'s fallback.
            return self
                .list_for_agents_limited(allowed_agent_ids, session_id, limit, since, until)
                .await;
        }

        let mut must: Vec<serde_json::Value> = Vec::new();
        if let Some(sid) = session_id {
            must.push(serde_json::json!({
                "key": "session_id",
                "match": { "value": sid }
            }));
        }
        must.push(serde_json::json!({
            "key": "agent_id",
            "match": { "any": allowed_agent_ids }
        }));
        Self::add_time_range_filter(&mut must, since, until);

        let search_body = serde_json::json!({
            "vector": embedding,
            "limit": limit,
            "with_payload": true,
            "filter": { "must": must }
        });

        let resp = self
            .request(
                reqwest::Method::POST,
                &format!("/collections/{}/points/search", self.collection),
            )
            .json(&search_body)
            .send()
            .await
            .context("failed to search Qdrant for allowed agent set")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("Qdrant search failed ({status}): {text}");
        }

        let result: QdrantSearchResult = resp.json().await?;

        let mut entries: Vec<MemoryEntry> = result
            .result
            .into_iter()
            .filter_map(|point| {
                let payload = point.payload?;
                let id = match &point.id {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return None,
                };

                Some(MemoryEntry {
                    principal_id: None,
                    id,
                    key: payload.key,
                    content: payload.content,
                    category: Self::parse_category(&payload.category),
                    timestamp: payload.timestamp,
                    session_id: payload.session_id,
                    score: Some(point.score),
                    namespace: "default".into(),
                    importance: None,
                    superseded_by: None,
                    kind: None,
                    pinned: false,
                    tenant_id: None,
                    agent_alias: payload.agent_id.clone(),
                    agent_id: payload.agent_id,
                })
            })
            .collect();

        entries.retain(|entry| crate::timestamp_in_range(&entry.timestamp, since, until));
        Ok(entries)
    }
}

impl ::zeroclaw_api::attribution::Attributable for QdrantMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Qdrant)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EmptyVectorEmbedding;

    #[async_trait::async_trait]
    impl EmbeddingProvider for EmptyVectorEmbedding {
        fn name(&self) -> &str {
            "empty"
        }

        fn dimensions(&self) -> usize {
            0
        }

        async fn embed(&self, _texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(vec![Vec::new()])
        }
    }

    /// Records the texts it is asked to embed and then fails, so recall
    /// returns right after the query embedding and never reaches the network.
    struct RecordingFailingEmbedding {
        texts: Arc<parking_lot::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl EmbeddingProvider for RecordingFailingEmbedding {
        fn name(&self) -> &str {
            "recording"
        }

        fn dimensions(&self) -> usize {
            4
        }

        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            self.texts
                .lock()
                .extend(texts.iter().map(|text| (*text).to_string()));
            anyhow::bail!("recording only")
        }
    }

    #[tokio::test]
    async fn archive_and_prompt_recall_embed_the_query_with_its_prefix() {
        let texts = Arc::new(parking_lot::Mutex::new(Vec::new()));
        // The embedder fails after recording, so each recall ends at the query
        // embedding; the URL is never contacted.
        let mem = QdrantMemory::new_lazy(
            "qdrant",
            "http://127.0.0.1:9",
            "memories",
            None,
            Arc::new(RecordingFailingEmbedding {
                texts: Arc::clone(&texts),
            }),
        )
        .with_query_prefix(Some("query: ".to_string()));
        mem.initialized.set(()).unwrap();

        assert!(mem.recall("red car", 5, None, None, None).await.is_err());
        assert!(
            mem.recall_for_agents(&["alpha"], "blue bike", 5, None, None, None)
                .await
                .is_err()
        );
        // Prompt recall feeds the injected memory block, so it must embed
        // the same instructed query as archive recall.
        assert!(mem.recall_for_prompt("green van", 5, None).await.is_err());
        assert!(
            mem.recall_for_prompt_for_agents(&["alpha"], "pink boat", 5, None)
                .await
                .is_err()
        );

        assert_eq!(
            *texts.lock(),
            vec![
                "query: red car".to_string(),
                "query: blue bike".to_string(),
                "query: green van".to_string(),
                "query: pink boat".to_string(),
            ]
        );
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;

        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            assert!(
                read > 0,
                "Qdrant fixture closed before the request body arrived"
            );
            request.extend_from_slice(&buffer[..read]);

            let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let header = String::from_utf8_lossy(&request[..header_end]);
            let content_length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then_some(value.trim())
                })
                .unwrap()
                .parse::<usize>()
                .unwrap();
            if request.len() >= header_end + 4 + content_length {
                return String::from_utf8(request).unwrap();
            }
        }
    }

    fn qdrant_fixture_point(id: usize) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "payload": {
                "key": format!("key-{id}"),
                "content": format!("content-{id}"),
                "category": "daily",
                "timestamp": "2026-08-25T00:00:00Z",
                "agent_id": "alpha"
            }
        })
    }

    struct CountingEmbedding {
        calls: std::sync::atomic::AtomicUsize,
        empty: bool,
    }
    #[async_trait::async_trait]
    impl EmbeddingProvider for CountingEmbedding {
        fn name(&self) -> &str {
            "fixture"
        }
        fn dimensions(&self) -> usize {
            2
        }
        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![
                if self.empty {
                    Vec::new()
                } else {
                    vec![1.0, 0.0]
                };
                texts.len()
            ])
        }
    }

    // HTTP mock, not real Qdrant ranking evidence. Exact request scripts plus
    // the call counter catch restarts, missing/extra pages and repeated embeds.
    fn prompt_fixture(
        responses: Vec<(usize, serde_json::Value, serde_json::Value, bool)>,
        search: bool,
        empty: bool,
    ) -> (
        QdrantMemory,
        Arc<CountingEmbedding>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            for (limit, offset, response, fail) in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "missing request");
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                // Windows (and BSD/macOS) inherit non-blocking mode from the
                // listening socket; switch the accepted stream back to blocking
                // before `read_http_request` calls `Read::read`.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let request = read_http_request(&mut stream);
                let endpoint = if search { "search" } else { "scroll" };
                assert!(request.starts_with(&format!("POST /collections/test/points/{endpoint} ")));
                let body: serde_json::Value =
                    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                assert_eq!(body["limit"], limit);
                assert_eq!(body["offset"], offset);
                assert_eq!(
                    body["filter"]["must"],
                    serde_json::json!([
                        {"key": "session_id", "match": {"value": "session"}},
                        {"key": "agent_id", "match": {"any": ["alpha"]}}
                    ])
                );
                let response = response.to_string();
                let status = if fail {
                    "500 Internal Server Error"
                } else {
                    "200 OK"
                };
                let written = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                if response.len() <= PROMPT_PAGE_BYTES {
                    written.unwrap();
                }
            }
            // Keep accepting until the test has observed the return and joins.
            // A forbidden extra request must fail this test, not be hidden by
            // production partial-result-on-error behavior.
            let until = std::time::Instant::now() + std::time::Duration::from_millis(100);
            while std::time::Instant::now() < until {
                assert!(
                    listener.accept().is_err(),
                    "unexpected extra prompt request"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        let embedder = Arc::new(CountingEmbedding {
            calls: std::sync::atomic::AtomicUsize::new(0),
            empty,
        });
        let mem = QdrantMemory::new_lazy("test", &url, "test", None, embedder.clone());
        mem.initialized.set(()).unwrap();
        (mem, embedder, server)
    }

    fn prompt_point(id: usize, key: &str) -> serde_json::Value {
        let mut point = qdrant_fixture_point(id);
        point["payload"]["key"] = serde_json::json!(key);
        point["payload"]["session_id"] = serde_json::json!("session");
        point["score"] = serde_json::json!(0.8);
        point
    }

    #[tokio::test]
    async fn prompt_pages_advance_over_malformed_points_embed_once_and_keep_archive() {
        let mut first: Vec<_> = (0..PROMPT_PAGE_POINTS)
            .map(|i| prompt_point(i, "user_msg_raw"))
            .collect();
        first[0] = serde_json::json!({"id": 0, "score": 1.0});
        first[1] = serde_json::json!({"id": 1, "payload": {"key": 42}, "score": 1.0});
        first[2]["id"] = serde_json::json!({"unsupported": true});
        let (mem, embedder, server) = prompt_fixture(
            vec![
                (
                    64,
                    serde_json::json!(0),
                    serde_json::json!({"result": first}),
                    false,
                ),
                (
                    64,
                    serde_json::json!(64),
                    serde_json::json!({"result": [prompt_point(99, "fact")]}),
                    false,
                ),
                (
                    1,
                    serde_json::Value::Null,
                    serde_json::json!({"result": [prompt_point(1, "user_msg_raw")]}),
                    false,
                ),
            ],
            true,
            false,
        );
        assert!(
            mem.recall_for_prompt_for_agents(&["alpha"], "query", 0, Some("session"))
                .await
                .unwrap()
                .is_empty()
        );
        let entries = mem
            .recall_for_prompt_for_agents(&["alpha"], "query", 5, Some("session"))
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "fact");
        assert_eq!(embedder.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let archive = mem
            .recall_for_agents(&["alpha"], "query", 1, Some("session"), None, None)
            .await
            .unwrap();
        assert_eq!(archive[0].key, "user_msg_raw");
        assert_eq!(embedder.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn prompt_work_budget_returns_partial_without_extra_requests() {
        let responses = (0..PROMPT_MAX_PAGES)
            .map(|page| {
                let mut points: Vec<_> = (0..PROMPT_PAGE_POINTS)
                    .map(|i| prompt_point(page * 64 + i, "user_msg_raw"))
                    .collect();
                if page == 0 {
                    points[0] = prompt_point(0, "fact");
                }
                (
                    64,
                    serde_json::json!(page * 64),
                    serde_json::json!({"result": points}),
                    false,
                )
            })
            .collect();
        let (mem, embedder, server) = prompt_fixture(responses, true, false);
        let entries = mem
            .recall_for_prompt_for_agents(&["alpha"], "query", 5, Some("session"))
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "fact");
        assert_eq!(embedder.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn prompt_page_failure_keeps_previously_found_fact() {
        let points: Vec<_> = (0..64)
            .map(|i| prompt_point(i, if i == 0 { "fact" } else { "user_msg_raw" }))
            .collect();
        let (mem, embedder, server) = prompt_fixture(
            vec![
                (
                    64,
                    serde_json::json!(0),
                    serde_json::json!({"result": points}),
                    false,
                ),
                (
                    64,
                    serde_json::json!(64),
                    serde_json::json!({"error": "fixture"}),
                    true,
                ),
            ],
            true,
            false,
        );
        let entries = mem
            .recall_for_prompt_for_agents(&["alpha"], "query", 5, Some("session"))
            .await
            .unwrap();
        assert_eq!(entries[0].key, "fact");
        assert_eq!(embedder.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.join().unwrap();
        let (mem, _, server) = prompt_fixture(
            vec![(
                64,
                serde_json::json!(0),
                serde_json::json!({"error": "fixture"}),
                true,
            )],
            true,
            false,
        );
        assert!(
            mem.recall_for_prompt_for_agents(&["alpha"], "query", 5, Some("session"))
                .await
                .is_err()
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn prompt_scroll_and_fallback_follow_raw_cursor_and_stop_cycles() {
        for (query, expected_embeds) in [("*", 0), ("fallback", 1)] {
            let (mem, embedder, server) = prompt_fixture(
                vec![
                    (
                        64,
                        serde_json::Value::Null,
                        serde_json::json!({"result": {
                    "points": [{"id": 1}], "next_page_offset": "next"}}),
                        false,
                    ),
                    (
                        64,
                        serde_json::json!("next"),
                        serde_json::json!({"result": {
                    "points": [prompt_point(2, "fact")], "next_page_offset": "next"}}),
                        false,
                    ),
                ],
                false,
                true,
            );
            let entries = mem
                .recall_for_prompt_for_agents(&["alpha"], query, 5, Some("session"))
                .await
                .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].key, "fact");
            assert_eq!(entries[0].score, None);
            assert_eq!(
                embedder.calls.load(std::sync::atomic::Ordering::SeqCst),
                expected_embeds
            );
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn prompt_response_byte_budget_rejects_oversized_page() {
        let (mem, _, server) = prompt_fixture(
            vec![(
                64,
                serde_json::json!(0),
                serde_json::json!({"padding": "x".repeat(PROMPT_PAGE_BYTES)}),
                false,
            )],
            true,
            false,
        );
        assert!(
            mem.recall_for_prompt_for_agents(&["alpha"], "query", 5, Some("session"))
                .await
                .is_err()
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn prompt_pages_stop_at_requested_count_and_empty_exhaustion() {
        for (points, expected) in [(vec![prompt_point(1, "fact")], 1), (vec![], 0)] {
            let (mem, embedder, server) = prompt_fixture(
                vec![(
                    64,
                    serde_json::json!(0),
                    serde_json::json!({"result": points}),
                    false,
                )],
                true,
                false,
            );
            let entries = mem
                .recall_for_prompt_for_agents(&["alpha"], "query", 1, Some("session"))
                .await
                .unwrap();
            assert_eq!(entries.len(), expected);
            assert_eq!(embedder.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            server.join().unwrap();
        }
    }

    struct VectorEmbedding;

    #[async_trait::async_trait]
    impl EmbeddingProvider for VectorEmbedding {
        fn name(&self) -> &str {
            "fixture"
        }

        fn dimensions(&self) -> usize {
            2
        }

        async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    #[tokio::test]
    async fn time_bounded_recall_compares_rfc3339_instants() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let since = "2026-09-26T12:00:00+08:00";
        let until = "2026-09-26T06:00:00Z";
        let server = thread::spawn(move || {
            for index in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                // Windows (and BSD/macOS) inherit non-blocking mode from the
                // listening socket; switch the accepted stream back to blocking
                // before `read_http_request` calls `Read::read`.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let request = read_http_request(&mut stream);
                let body: serde_json::Value =
                    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                let vector = index < 2;
                assert!(request.starts_with(if vector {
                    "POST /collections/mem/points/search "
                } else {
                    "POST /collections/mem/points/scroll "
                }));
                let must = body["filter"]["must"].as_array().unwrap();
                assert!(
                    must.iter()
                        .any(|condition| condition["key"] == "session_id")
                );
                assert_eq!(
                    must.iter().any(|condition| condition["key"] == "agent_id"),
                    index % 2 == 1
                );
                if vector {
                    assert_eq!(body["vector"], serde_json::json!([1.0, 0.0]));
                    assert!(must.iter().any(|condition| condition
                        == &serde_json::json!({
                            "key": "timestamp", "range": {"gte": since, "lte": until}
                        })));
                }
                let points: Vec<_> = [
                    "2026-09-26T04:00:00.000+00:00",
                    "2026-09-26T05:00:00.500000+00:00",
                    "2026-09-26T06:00:00+00:00",
                    "2026-09-26T03:59:59Z",
                    "2026-09-26T06:00:00.001Z",
                ]
                .into_iter()
                .enumerate()
                .map(|(id, timestamp)| {
                    let mut point = qdrant_fixture_point(id);
                    point["payload"]["timestamp"] = timestamp.into();
                    point["payload"]["session_id"] = "session".into();
                    point["score"] = serde_json::json!(0.9);
                    point
                })
                .collect();
                let response = if vector {
                    serde_json::json!({"result": points})
                } else {
                    serde_json::json!({"result": {"points": points, "next_page_offset": null}})
                }
                .to_string();
                write!(stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(), response).unwrap();
            }
        });

        let mut results = Vec::new();
        for mode in 0..3 {
            let embedder: Arc<dyn EmbeddingProvider> = if mode == 0 {
                Arc::new(VectorEmbedding)
            } else {
                Arc::new(EmptyVectorEmbedding)
            };
            let mem = QdrantMemory::new_lazy("test", &endpoint, "mem", None, embedder);
            mem.initialized.set(()).unwrap();
            let query = if mode == 1 { "" } else { "keyword" };
            results.push(
                Memory::recall(&mem, query, 10, Some("session"), Some(since), Some(until))
                    .await
                    .unwrap(),
            );
            results.push(
                Memory::recall_for_agents(
                    &mem,
                    &["alpha"],
                    query,
                    10,
                    Some("session"),
                    Some(since),
                    Some(until),
                )
                .await
                .unwrap(),
            );
        }
        server.join().unwrap();
        for (path, entries) in results.iter().enumerate() {
            let ids: Vec<_> = entries.iter().map(|entry| entry.id.as_str()).collect();
            assert_eq!(ids, ["0", "1", "2"], "recall path {path}");
        }
    }

    #[tokio::test]
    async fn store_deletes_replaced_points_only_after_the_upsert_succeeds() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            // Two stores: scroll + failed upsert, then scroll + upsert + delete.
            for index in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                // Windows (and BSD/macOS) inherit non-blocking mode from the
                // listening socket; switch the accepted stream back to blocking
                // before `read_http_request` calls `Read::read`.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let request = read_http_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default().to_string();
                let body: serde_json::Value =
                    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                let (status, response) = match index {
                    0 | 2 => {
                        assert!(
                            first_line.starts_with("POST /collections/mem/points/scroll "),
                            "request {index} must list the replaced points, got: {first_line}"
                        );
                        let must = body["filter"]["must"].as_array().unwrap();
                        assert!(must.contains(
                            &serde_json::json!({"key": "key", "match": {"value": "alpha-key"}})
                        ));
                        assert!(must.contains(
                            &serde_json::json!({"key": "agent_id", "match": {"value": "default"}})
                        ));
                        (
                            "200 OK",
                            r#"{"result":{"points":[{"id":"old-point"}],"next_page_offset":null}}"#,
                        )
                    }
                    1 | 3 => {
                        assert!(
                            first_line.starts_with("PUT /collections/mem/points?wait=true "),
                            "request {index} must be the upsert, got: {first_line}"
                        );
                        if index == 1 {
                            ("503 Service Unavailable", r#"{"status":"unavailable"}"#)
                        } else {
                            ("200 OK", r#"{"result":{"status":"completed"}}"#)
                        }
                    }
                    _ => {
                        assert!(
                            first_line
                                .starts_with("POST /collections/mem/points/delete?wait=true "),
                            "request {index} must be the cleanup, got: {first_line}"
                        );
                        // Only the points seen before the upsert, never a
                        // filter that could catch a concurrent write's point.
                        assert_eq!(body, serde_json::json!({"points": ["old-point"]}));
                        ("200 OK", r#"{"result":{"status":"completed"}}"#)
                    }
                };
                write!(stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(), response).unwrap();
            }
        });

        let mem = QdrantMemory::new_lazy("test", &endpoint, "mem", None, Arc::new(VectorEmbedding));
        mem.initialized.set(()).unwrap();

        let err = Memory::store(&mem, "alpha-key", "new", MemoryCategory::Core, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");
        Memory::store(&mem, "alpha-key", "new", MemoryCategory::Core, None)
            .await
            .unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn get_for_agent_returns_the_newest_of_overlapping_writes() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            assert!(request.starts_with("POST /collections/mem/points/scroll "));
            // Two stores to one key overlapped and both points survived.
            let point = |id: &str, content: &str, timestamp: &str| {
                serde_json::json!({
                    "id": id,
                    "payload": {
                        "key": "alpha-key",
                        "content": content,
                        "category": "core",
                        "timestamp": timestamp,
                        "agent_id": "alpha"
                    }
                })
            };
            let response = serde_json::json!({"result": {
                "points": [
                    point("p1", "older", "2026-08-25T00:00:01+00:00"),
                    point("p2", "newest", "2026-08-25T00:00:03+00:00"),
                    point("p3", "middle", "2026-08-25T00:00:02+00:00"),
                ],
                "next_page_offset": null
            }})
            .to_string();
            write!(stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(), response).unwrap();
        });

        let mem = QdrantMemory::new_lazy("test", &endpoint, "mem", None, Arc::new(VectorEmbedding));
        mem.initialized.set(()).unwrap();
        let entry = Memory::get_for_agent(&mem, "alpha-key", "alpha")
            .await
            .unwrap()
            .unwrap();
        server.join().unwrap();
        assert_eq!(entry.content, "newest");
    }

    #[tokio::test]
    async fn list_operations_follow_qdrant_scroll_continuation() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for request_index in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_http_request(&mut stream);
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let body: serde_json::Value = serde_json::from_str(body).unwrap();

                assert_eq!(
                    body["filter"]["must"].as_array().is_some_and(|must| {
                        must.iter().any(|condition| condition["key"] == "agent_id")
                    }),
                    request_index < 2,
                    "scoped and unscoped list requests must keep their filters"
                );
                let expected_offset = (request_index % 2 == 1).then(|| serde_json::json!(1000));
                assert_eq!(
                    body.get("offset"),
                    expected_offset.as_ref(),
                    "the second page must carry Qdrant's continuation offset"
                );

                let points: Vec<_> = if request_index % 2 == 0 {
                    (0..1000).map(qdrant_fixture_point).collect()
                } else {
                    vec![qdrant_fixture_point(1000)]
                };
                let next_page_offset = if request_index % 2 == 0 {
                    serde_json::json!(1000)
                } else {
                    serde_json::Value::Null
                };
                let response_body = serde_json::json!({
                    "result": {
                        "points": points,
                        "next_page_offset": next_page_offset
                    }
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                )
                .unwrap();
            }
        });

        let mem = QdrantMemory::new_lazy(
            "test",
            &endpoint,
            "mem",
            None,
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding),
        );
        let scoped = mem.list_for_agents(&["alpha"], None, None).await.unwrap();
        let unscoped = Memory::list(&mem, None, None).await.unwrap();
        server.join().unwrap();

        assert_eq!(scoped.len(), 1001);
        assert_eq!(unscoped.len(), 1001);
    }

    #[tokio::test]
    async fn scoped_recent_and_fallback_recall_do_not_follow_pages_after_limit() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_http_request(&mut stream);
                let body = request.split_once("\r\n\r\n").unwrap().1;
                let body: serde_json::Value = serde_json::from_str(body).unwrap();

                assert_eq!(body["limit"], 2);
                assert!(body["filter"]["must"].as_array().is_some_and(|must| {
                    must.iter().any(|condition| condition["key"] == "agent_id")
                }));

                let response_body = serde_json::json!({
                    "result": {
                        "points": [qdrant_fixture_point(0), qdrant_fixture_point(1)],
                        "next_page_offset": 2
                    }
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                )
                .unwrap();
            }
        });

        let mem = QdrantMemory::new_lazy(
            "test",
            &endpoint,
            "mem",
            None,
            Arc::new(EmptyVectorEmbedding),
        );
        let recent = Memory::recall_for_agents(&mem, &["alpha"], "", 2, None, None, None)
            .await
            .unwrap();
        let fallback = Memory::recall_for_agents(&mem, &["alpha"], "keyword", 2, None, None, None)
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(recent.len(), 2);
        assert_eq!(fallback.len(), 2);
    }

    #[test]
    fn refresh_embedder_swaps_embedder_in_place() {
        let mem = QdrantMemory::new_lazy(
            "test",
            "http://localhost:6333",
            "mem",
            None,
            Arc::new(zeroclaw_providers::embedding::NoopEmbedding), // dims 0
        );
        assert_eq!(mem.embedder_dimensions(), 0);

        Memory::refresh_embedder(
            &mem,
            "openai",
            Some("sk-test"),
            "text-embedding-3-small",
            1536,
        );

        assert_eq!(
            mem.embedder_dimensions(),
            1536,
            "refresh_embedder must install the resolved provider's embedder"
        );
    }

    #[test]
    fn category_to_str_maps_known_categories() {
        assert_eq!(QdrantMemory::category_to_str(&MemoryCategory::Core), "core");
        assert_eq!(
            QdrantMemory::category_to_str(&MemoryCategory::Daily),
            "daily"
        );
        assert_eq!(
            QdrantMemory::category_to_str(&MemoryCategory::Conversation),
            "conversation"
        );
        assert_eq!(
            QdrantMemory::category_to_str(&MemoryCategory::Custom("notes".into())),
            "notes"
        );
    }

    #[test]
    fn parse_category_maps_known_and_custom_values() {
        assert_eq!(QdrantMemory::parse_category("core"), MemoryCategory::Core);
        assert_eq!(QdrantMemory::parse_category("daily"), MemoryCategory::Daily);
        assert_eq!(
            QdrantMemory::parse_category("conversation"),
            MemoryCategory::Conversation
        );
        assert_eq!(
            QdrantMemory::parse_category("custom_notes"),
            MemoryCategory::Custom("custom_notes".into())
        );
    }

    #[test]
    fn memory_payload_serializes_correctly() {
        let payload = MemoryPayload {
            key: "test_key".into(),
            content: "test content".into(),
            category: "core".into(),
            timestamp: "2026-02-20T00:00:00Z".into(),
            session_id: Some("session-1".into()),
            agent_id: None,
        };

        let json = serde_json::to_string(&payload).unwrap();
        assert!(json.contains("test_key"));
        assert!(json.contains("test content"));
        assert!(json.contains("session-1"));
    }

    #[test]
    fn memory_payload_skips_none_session_id() {
        let payload = MemoryPayload {
            key: "test_key".into(),
            content: "test content".into(),
            category: "core".into(),
            timestamp: "2026-02-20T00:00:00Z".into(),
            session_id: None,
            agent_id: None,
        };

        let json = serde_json::to_string(&payload).unwrap();
        assert!(!json.contains("session_id"));
        assert!(!json.contains("agent_id"));
    }
}

//! Conflict resolution for memory entries.

use super::traits::{Memory, MemoryCategory, MemoryEntry};
use zeroclaw_api::attribution::{MemoryKind, Role};

/// Check for conflicting memories and mark old ones as superseded.
/// Returns the list of entry IDs that were superseded.
pub async fn check_and_resolve_conflicts(
    memory: &dyn Memory,
    key: &str,
    content: &str,
    category: &MemoryCategory,
    threshold: f64,
) -> anyhow::Result<Vec<String>> {
    // Only check conflicts for Core memories
    if !matches!(category, MemoryCategory::Core) {
        return Ok(Vec::new());
    }

    // Named handles can recall peer rows through read grants. Automatic
    // retirement requires owner-scoped evidence of replacement.
    if matches!(
        memory.role(),
        Role::Memory(MemoryKind::AgentScoped | MemoryKind::AgentScopedMarkdown)
    ) {
        return Ok(Vec::new());
    }

    // Search for similar existing entries
    let candidates = memory.recall(content, 10, None, None, None).await?;

    let mut superseded = Vec::new();
    for candidate in &candidates {
        if candidate.key == key {
            continue; // Same key = update, not conflict
        }
        if !matches!(candidate.category, MemoryCategory::Core) {
            continue;
        }
        if let Some(score) = candidate.score
            && score > threshold
            && candidate.content != content
        {
            superseded.push(candidate.id.clone());
        }
    }

    Ok(superseded)
}

/// Mark entries as superseded in SQLite by setting their `superseded_by` column.
pub fn mark_superseded(
    conn: &rusqlite::Connection,
    superseded_ids: &[String],
    new_id: &str,
) -> anyhow::Result<()> {
    if superseded_ids.is_empty() {
        return Ok(());
    }

    for id in superseded_ids {
        conn.execute(
            "UPDATE memories SET superseded_by = ?1 WHERE id = ?2",
            rusqlite::params![new_id, id],
        )?;
    }

    Ok(())
}

/// Simple text-based conflict detection without embeddings.
/// Uses token overlap (Jaccard similarity) as a fast approximation
/// when vector embeddings are unavailable.
pub fn jaccard_similarity(a: &str, b: &str) -> f64 {
    let words_a: std::collections::HashSet<&str> = a.split_whitespace().collect();
    let words_b: std::collections::HashSet<&str> = b.split_whitespace().collect();

    if words_a.is_empty() && words_b.is_empty() {
        return 1.0;
    }
    if words_a.is_empty() || words_b.is_empty() {
        return 0.0;
    }

    let intersection = words_a.intersection(&words_b).count();
    let union = words_a.union(&words_b).count();

    if union == 0 {
        0.0
    } else {
        intersection as f64 / union as f64
    }
}

/// Find potentially conflicting entries using text similarity when embeddings
/// are not available. Returns entries above the threshold.
pub fn find_text_conflicts(
    entries: &[MemoryEntry],
    new_content: &str,
    threshold: f64,
) -> Vec<String> {
    entries
        .iter()
        .filter(|e| {
            matches!(e.category, MemoryCategory::Core)
                && e.superseded_by.is_none()
                && jaccard_similarity(&e.content, new_content) > threshold
                && e.content != new_content
        })
        .map(|e| e.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentScopedMarkdownMemory, AuditedMemory, MarkdownMemory, MarkdownPeer};
    use std::sync::Arc;

    #[tokio::test]
    async fn agent_scoped_markdown_skips_conflict_retirement() -> anyhow::Result<()> {
        let workspace = tempfile::tempdir()?;
        let owner = MarkdownMemory::new("owner", &workspace.path().join("owner"));
        let peer = MarkdownMemory::new("peer", &workspace.path().join("peer"));
        peer.store(
            "previous",
            "Pickup at the amber gate",
            MemoryCategory::Core,
            None,
        )
        .await?;
        let scoped = AgentScopedMarkdownMemory::new(
            "owner",
            Arc::new(owner),
            vec![MarkdownPeer {
                alias: "peer".into(),
                memory: Arc::new(peer),
                allowed_categories: None,
            }],
        );
        let audited = AuditedMemory::new(scoped, workspace.path())?;

        let content = "Pickup at the cobalt gate";
        let candidates = audited.recall(content, 10, None, None, None).await?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].agent_alias.as_deref(), Some("peer"));
        assert!(candidates[0].score.is_some_and(|score| score > 0.0));

        let superseded =
            check_and_resolve_conflicts(&audited, "current", content, &MemoryCategory::Core, 0.0)
                .await?;
        assert!(superseded.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn unscoped_markdown_returns_conflicting_core_id() -> anyhow::Result<()> {
        let workspace = tempfile::tempdir()?;
        let memory = MarkdownMemory::new("markdown", workspace.path());
        memory
            .store(
                "previous",
                "Pickup at the amber gate",
                MemoryCategory::Core,
                None,
            )
            .await?;
        let previous = memory.get("previous").await?.expect("stored Core entry");

        let superseded = check_and_resolve_conflicts(
            &memory,
            "current",
            "Pickup at the cobalt gate",
            &MemoryCategory::Core,
            0.0,
        )
        .await?;
        assert_eq!(superseded, vec![previous.id]);
        Ok(())
    }

    #[test]
    fn jaccard_identical_strings() {
        let sim = jaccard_similarity("hello world", "hello world");
        assert!((sim - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn jaccard_disjoint_strings() {
        let sim = jaccard_similarity("hello world", "foo bar");
        assert!(sim.abs() < f64::EPSILON);
    }

    #[test]
    fn jaccard_partial_overlap() {
        let sim = jaccard_similarity("the quick brown fox", "the slow brown dog");
        // overlap: "the", "brown" = 2; union: "the", "quick", "brown", "fox", "slow", "dog" = 6
        assert!((sim - 2.0 / 6.0).abs() < 0.01);
    }

    #[test]
    fn jaccard_empty_strings() {
        assert!((jaccard_similarity("", "") - 1.0).abs() < f64::EPSILON);
        assert!(jaccard_similarity("hello", "").abs() < f64::EPSILON);
        assert!(jaccard_similarity("", "hello").abs() < f64::EPSILON);
    }

    #[test]
    fn find_text_conflicts_filters_correctly() {
        let entries = vec![
            MemoryEntry {
                principal_id: None,
                id: "1".into(),
                key: "pref".into(),
                content: "User prefers Rust for systems work".into(),
                category: MemoryCategory::Core,
                timestamp: "now".into(),
                session_id: None,
                score: None,
                namespace: "default".into(),
                importance: Some(0.7),
                superseded_by: None,
                kind: None,
                pinned: false,
                tenant_id: None,
                agent_alias: None,
                agent_id: None,
            },
            MemoryEntry {
                principal_id: None,
                id: "2".into(),
                key: "daily1".into(),
                content: "User prefers Rust for systems work".into(),
                category: MemoryCategory::Daily,
                timestamp: "now".into(),
                session_id: None,
                score: None,
                namespace: "default".into(),
                importance: Some(0.3),
                superseded_by: None,
                kind: None,
                pinned: false,
                tenant_id: None,
                agent_alias: None,
                agent_id: None,
            },
        ];

        // Only Core entries should be flagged
        let conflicts = find_text_conflicts(&entries, "User now prefers Go for systems work", 0.3);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0], "1");
    }

    #[test]
    fn jaccard_deduplicates_repeated_words() {
        // Token sets ignore repeats: {a, b} vs {a, b} are identical.
        assert!((jaccard_similarity("a a b", "a b b") - 1.0).abs() < f64::EPSILON);
        // {a, b} vs {a} -> intersection 1 / union 2.
        assert!((jaccard_similarity("a a b", "a") - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn find_text_conflicts_skips_superseded_and_identical() {
        let entry = |id: &str, content: &str, superseded: Option<String>| MemoryEntry {
            principal_id: None,
            id: id.into(),
            key: "k".into(),
            content: content.into(),
            category: MemoryCategory::Core,
            timestamp: "now".into(),
            session_id: None,
            score: None,
            namespace: "default".into(),
            importance: Some(0.7),
            superseded_by: superseded,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: None,
            agent_id: None,
        };
        let entries = vec![
            entry("active", "User prefers Rust for systems work", None),
            entry(
                "old",
                "User prefers Rust for systems work",
                Some("x".into()),
            ),
        ];

        // The already-superseded "old" entry is skipped; only "active" conflicts.
        let conflicts = find_text_conflicts(&entries, "User now prefers Go for systems work", 0.3);
        assert_eq!(conflicts, vec!["active".to_string()]);

        // An identical new_content is an update, not a conflict.
        let none = find_text_conflicts(&entries, "User prefers Rust for systems work", 0.3);
        assert!(none.is_empty());
    }
}

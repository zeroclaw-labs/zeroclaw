//! Search behavior of a persistent lexical memory store, observed through the public API.

use anyhow::Result;
use std::{path::Path, sync::Arc};
use tempfile::tempdir;
use zeroclaw_memory::{
    AgentMemoryGrant, AgentScopedMemory, Memory,
    MemoryCategory::{Conversation, Core, Daily},
    PrincipalPlaneMemory, SqliteMemory,
    traits::PrincipalScope,
};

fn open(workspace: &Path) -> Result<Arc<dyn Memory>> {
    Ok(Arc::new(SqliteMemory::new("test", workspace)?))
}

async fn matching_keys(db: &dyn Memory, query: &str, limit: usize) -> Result<Vec<String>> {
    let hits = db.recall(query, limit, None, None, None).await?;
    let mut keys: Vec<_> = hits.into_iter().map(|entry| entry.key).collect();
    keys.sort(); // Compare membership, not a particular backend's relevance scores.
    Ok(keys)
}

#[tokio::test]
async fn edits_and_deletes_survive_reopen_in_search() -> Result<()> {
    let dir = tempdir()?;
    let db = open(dir.path())?;
    db.store("note", "orchard", Core, None).await?;
    assert_eq!(matching_keys(db.as_ref(), "orchard", 2).await?, ["note"]);
    db.store("note", "meadow", Core, None).await?;
    drop(db);

    let db = open(dir.path())?;
    assert!(matching_keys(db.as_ref(), "orchard", 2).await?.is_empty());
    assert_eq!(matching_keys(db.as_ref(), "meadow", 2).await?, ["note"]);
    assert!(db.forget("note").await?);
    drop(db);

    let db = open(dir.path())?;
    assert!(db.get("note").await?.is_none());
    assert!(matching_keys(db.as_ref(), "meadow", 2).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn prefix_search_matches_tokens_in_keys_and_content_not_infixes() -> Result<()> {
    let dir = tempdir()?;
    let db = open(dir.path())?;
    for (key, content) in [
        ("redwing", "bird"),
        ("tree", "coastal REDWOOD"),
        ("hill", "MÄKI"),
        ("decoy", "infraredwood hämärä"),
    ] {
        db.store(key, content, Core, None).await?;
    }
    assert_eq!(
        matching_keys(db.as_ref(), "REDW*", 8).await?,
        ["redwing", "tree"]
    );
    assert_eq!(matching_keys(db.as_ref(), "mä*", 8).await?, ["hill"]);
    Ok(())
}

#[tokio::test]
async fn a_category_grant_returns_the_permitted_hit_at_limit_one() -> Result<()> {
    let dir = tempdir()?;
    let db = open(dir.path())?;
    let reader = db.ensure_agent_uuid("reader").await?;
    let authors = [
        db.ensure_agent_uuid("alpha").await?,
        db.ensure_agent_uuid("beta").await?,
    ];
    for (i, author) in authors.iter().enumerate() {
        let writer = AgentScopedMemory::new(db.clone(), author, []);
        for category in [Core, Daily, Conversation] {
            writer
                .store(&format!("{i}-{category}"), "beacon", category, Some("room"))
                .await?;
        }
    }

    // Same matches for every reader. By rotating the grant, every candidate must win
    // once, including those outside the unfiltered top results, regardless of tie order.
    for (i, author) in authors.iter().enumerate() {
        for category in [Core, Daily, Conversation] {
            let view = AgentScopedMemory::new_with_grants(
                db.clone(),
                &reader,
                [AgentMemoryGrant {
                    agent_id: author.clone(),
                    categories: Some([category.to_string()].into()),
                }],
            );
            for query in ["beacon", "*"] {
                let hits = view.recall(query, 1, Some("room"), None, None).await?;
                let keys: Vec<_> = hits.iter().map(|e| e.key.as_str()).collect();
                assert_eq!(keys, [format!("{i}-{category}")], "query={query}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn superseded_rows_disappear_from_keyword_and_recent_recall() -> Result<()> {
    let dir = tempdir()?;
    let db = open(dir.path())?;
    db.store("old", "route north", Core, None).await?;
    db.store("new", "route west", Core, None).await?;
    let old = db.get("old").await?.expect("stored old route");
    let new = db.get("new").await?.expect("stored new route");
    db.supersede(&[old.id], &new.id).await?;
    drop(db);

    let db = open(dir.path())?;
    for query in ["route", "*"] {
        assert_eq!(
            matching_keys(db.as_ref(), query, 4).await?,
            ["new"],
            "query={query}"
        );
    }
    assert_eq!(
        db.get("old")
            .await?
            .expect("superseded, not deleted")
            .superseded_by,
        Some(new.id)
    );
    Ok(())
}

#[tokio::test]
async fn shared_and_private_search_keep_same_key_rows_in_their_own_scopes() -> Result<()> {
    let dir = tempdir()?;
    let db = open(dir.path())?;
    let owner = PrincipalScope::new("principal-a");
    let scopes = [
        owner.clone(),
        owner.clone().with_tenant(Some(String::new())),
        owner.clone().with_namespace(Some("notes".into())),
        owner.with_agent(Some("worker".into())),
        PrincipalScope::new("principal-b"),
    ];
    db.store("note", "marker shared", Core, Some("room"))
        .await?;
    for (i, scope) in scopes.iter().enumerate() {
        let view = PrincipalPlaneMemory::new(db.clone(), scope.clone());
        view.store("note", &format!("marker private {i}"), Core, Some("room"))
            .await?;
    }
    drop(db);

    let db = open(dir.path())?;
    for (i, scope) in scopes.iter().enumerate() {
        let view = PrincipalPlaneMemory::new(db.clone(), scope.clone());
        let hits = view.recall("marker", 10, Some("room"), None, None).await?;
        let contents: Vec<_> = hits.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(contents, [format!("marker private {i}")], "scope={scope:?}");
    }
    let hits = db.recall("marker", 10, Some("room"), None, None).await?;
    let contents: Vec<_> = hits.iter().map(|e| e.content.as_str()).collect();
    assert_eq!(contents, ["marker shared"]);
    Ok(())
}

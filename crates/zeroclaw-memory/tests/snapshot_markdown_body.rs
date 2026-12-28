use tempfile::TempDir;
use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory, snapshot};

#[tokio::test]
async fn snapshot_recovery_preserves_markdown_in_the_saved_memory() {
    let source = TempDir::new().unwrap();
    let target = TempDir::new().unwrap();
    let memory = SqliteMemory::new("sqlite", source.path()).unwrap();
    let content =
        "# Release notes\n\nFirst batch\n\n---\n\n*Created: draft in May*\n\nSecond batch";
    memory
        .store("release_notes", content, MemoryCategory::Core, None)
        .await
        .unwrap();
    memory
        .store("project_name", "Build Planner", MemoryCategory::Core, None)
        .await
        .unwrap();
    drop(memory);

    assert_eq!(snapshot::export_snapshot(source.path()).unwrap(), 2);
    std::fs::copy(
        source.path().join(snapshot::SNAPSHOT_FILENAME),
        target.path().join(snapshot::SNAPSHOT_FILENAME),
    )
    .unwrap();
    assert!(snapshot::should_hydrate(target.path()));
    assert_eq!(snapshot::hydrate_from_snapshot(target.path()).unwrap(), 2);

    let restored = SqliteMemory::new("sqlite", target.path()).unwrap();
    let control = restored.get("project_name").await.unwrap().unwrap();
    assert_eq!(control.content, "Build Planner");
    let notes = restored.get("release_notes").await.unwrap().unwrap();
    assert_eq!(notes.content, content);
}

#[tokio::test]
async fn snapshot_recovery_preserves_key_heading_like_lines_in_a_note() {
    let source = TempDir::new().unwrap();
    let target = TempDir::new().unwrap();
    let memory = SqliteMemory::new("sqlite", source.path()).unwrap();
    let content = "before\n### 🔑 `example`\nafter\n```markdown\n    ### 🔑 `in-code`\n```\nend";
    memory
        .store("guide", content, MemoryCategory::Core, None)
        .await
        .unwrap();
    memory
        .store("other", "unrelated", MemoryCategory::Core, None)
        .await
        .unwrap();
    drop(memory);

    assert_eq!(snapshot::export_snapshot(source.path()).unwrap(), 2);
    std::fs::copy(
        source.path().join(snapshot::SNAPSHOT_FILENAME),
        target.path().join(snapshot::SNAPSHOT_FILENAME),
    )
    .unwrap();
    assert_eq!(snapshot::hydrate_from_snapshot(target.path()).unwrap(), 2);

    let restored = SqliteMemory::new("sqlite", target.path()).unwrap();
    let notes = restored.get("guide").await.unwrap().unwrap();
    assert_eq!(notes.content, content);
    assert!(restored.get("example").await.unwrap().is_none());
    assert!(restored.get("in-code").await.unwrap().is_none());
    assert_eq!(restored.count().await.unwrap(), 2);
}

#[tokio::test]
async fn snapshot_recovery_preserves_backslash_led_lines_in_a_note() {
    let source = TempDir::new().unwrap();
    let target = TempDir::new().unwrap();
    let memory = SqliteMemory::new("sqlite", source.path()).unwrap();
    let content =
        "keep literal slashes\n\\not a heading\n\\\\two backslashes\n\\### 🔑 `already-escaped`";
    memory
        .store("slashes", content, MemoryCategory::Core, None)
        .await
        .unwrap();
    drop(memory);

    assert_eq!(snapshot::export_snapshot(source.path()).unwrap(), 1);
    std::fs::copy(
        source.path().join(snapshot::SNAPSHOT_FILENAME),
        target.path().join(snapshot::SNAPSHOT_FILENAME),
    )
    .unwrap();
    assert_eq!(snapshot::hydrate_from_snapshot(target.path()).unwrap(), 1);

    let restored = SqliteMemory::new("sqlite", target.path()).unwrap();
    let notes = restored.get("slashes").await.unwrap().unwrap();
    assert_eq!(notes.content, content);
    assert_eq!(restored.count().await.unwrap(), 1);
}

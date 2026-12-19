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

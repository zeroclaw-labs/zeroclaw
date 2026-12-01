use tempfile::TempDir;
use zeroclaw_memory::{MarkdownMemory, Memory, MemoryCategory};

#[tokio::test]
async fn markdown_get_matches_the_stored_key_exactly() {
    let workspace = TempDir::new().unwrap();
    let memory = MarkdownMemory::new("markdown", workspace.path());
    for (key, content) in [
        ("release_plan_draft", "Draft schedule for review"),
        ("checklist", "Review release_plan before Thursday"),
        ("release_plan", "Confirmed schedule: Friday"),
    ] {
        memory
            .store(key, content, MemoryCategory::Core, None)
            .await
            .unwrap();
    }

    let list = memory.list(None, None).await.unwrap();
    let checklist = list
        .iter()
        .find(|row| row.content.contains("Thursday"))
        .unwrap();
    assert_eq!(
        memory.get(&checklist.key).await.unwrap().unwrap().id,
        checklist.id,
        "keys shown by list must still work"
    );

    let found = memory.get("release_plan").await.unwrap().unwrap();
    assert!(
        found.content.contains("Confirmed schedule: Friday"),
        "found: {}",
        found.content
    );
    assert!(memory.get("Thursday").await.unwrap().is_none());
}

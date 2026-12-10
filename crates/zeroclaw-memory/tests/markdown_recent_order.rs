use tempfile::TempDir;
use zeroclaw_memory::{MarkdownMemory, Memory, MemoryCategory};

#[tokio::test]
async fn markdown_recent_recall_returns_the_last_daily_append_first() {
    let workspace = TempDir::new().unwrap();
    let daily = workspace.path().join("memory");
    std::fs::create_dir(&daily).unwrap();
    std::fs::write(daily.join("2026-05-01.md"), "- Tuesday prep\n").unwrap();
    std::fs::write(
        daily.join("2026-05-02.md"),
        "- Morning schedule\n\n- Afternoon schedule\n",
    )
    .unwrap();
    let memory = MarkdownMemory::new("markdown", workspace.path());

    let prep = memory.recall("Tuesday", 1, None, None, None).await.unwrap();
    assert_eq!(prep[0].content, "Tuesday prep");

    let recent = memory.recall("*", 1, None, None, None).await.unwrap();
    assert_eq!(recent[0].content, "Afternoon schedule");
    let all = memory.recall("", 3, None, None, None).await.unwrap();
    assert_eq!(
        all.iter()
            .map(|row| row.content.as_str())
            .collect::<Vec<_>>(),
        ["Afternoon schedule", "Morning schedule", "Tuesday prep"]
    );
    let daily = memory
        .list(Some(&MemoryCategory::Daily), None)
        .await
        .unwrap();
    assert_eq!(daily[0].content, "Morning schedule");
}

use tempfile::TempDir;
use zeroclaw_memory::{MarkdownMemory, Memory, MemoryCategory};

#[tokio::test]
async fn markdown_multiline_store_recalls_the_whole_note() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("MEMORY.md"),
        concat!(
            "# Long-Term Memory\n\n",
            "- **old_note**: Single line\n",
            "- Handwritten note\n",
            "  - **old_indented**: First indented note\n",
            "  - **other_indented**: Second indented note\n",
        ),
    )
    .unwrap();
    let memory = MarkdownMemory::new("markdown", workspace.path());
    let content = "Release steps\n\n## Verification\n\n- Review draft\n- Record result";
    memory
        .store("release_steps", content, MemoryCategory::Core, None)
        .await
        .unwrap();
    memory
        .store("next_note", "Separate note", MemoryCategory::Core, None)
        .await
        .unwrap();

    let reopened = MarkdownMemory::new("markdown", workspace.path());
    let saved_note = format!("**release_steps**: {content}");
    let recalled = reopened
        .recall("Verification", 5, None, None, None)
        .await
        .unwrap();
    let contents: Vec<_> = recalled.iter().map(|row| row.content.as_str()).collect();
    assert_eq!(contents, [saved_note.as_str()]);

    let listed = reopened
        .list(Some(&MemoryCategory::Core), None)
        .await
        .unwrap();
    let contents: Vec<_> = listed.iter().map(|row| row.content.as_str()).collect();
    assert_eq!(
        contents,
        [
            "**old_note**: Single line",
            "Handwritten note",
            "**old_indented**: First indented note",
            "**other_indented**: Second indented note",
            saved_note.as_str(),
            "**next_note**: Separate note"
        ]
    );
}

use std::process::Command;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};

fn reindex(dir: &TempDir, backend: &str, provider: &str) -> anyhow::Result<String> {
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            r#"schema_version = 4
locale = "en"
[memory]
backend = "{backend}"
hygiene_enabled = false
embedding_provider = "{provider}"
embedding_model = "fixture"
embedding_dimensions = 2
"#
        ),
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
        .arg("--config-dir")
        .arg(dir.path())
        .args(["memory", "reindex"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn reindex_backend_markdown_does_not_claim_a_rebuild() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let stdout = reindex(&dir, "markdown", "none")?;
    assert!(!stdout.contains("FTS rebuilt"), "{stdout}");
    assert!(stdout.contains("Re-embedded 0 entries"), "{stdout}");
    Ok(())
}

#[tokio::test]
async fn reindex_backend_rebuilds_sqlite_even_without_embeddings() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let mem = SqliteMemory::new("sqlite", &dir.path().join("data"))?;
    mem.store("note", "calibration", MemoryCategory::Core, None)
        .await?;
    let matches = || {
        mem.connection().lock().query_row(
            "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'calibration'",
            [],
            |row| row.get::<_, i64>(0),
        )
    };
    assert_eq!(matches()?, 1);
    mem.connection().lock().execute(
        "INSERT INTO memories_fts(memories_fts) VALUES('delete-all')",
        [],
    )?;
    assert_eq!(matches()?, 0);

    let stdout = reindex(&dir, "sqlite", "none")?;
    assert!(stdout.contains("Re-embedded 0 entries"), "{stdout}");
    assert_eq!(matches()?, 1);
    Ok(())
}

#[test]
fn reindex_zero_on_an_empty_store_reports_the_count() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let stdout = reindex(&dir, "sqlite", "none")?;
    assert!(stdout.contains("Re-embedded 0 entries"), "{stdout}");
    Ok(())
}

#[tokio::test]
async fn reindex_zero_after_provider_failure_leaves_the_row_for_retry() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let dir = TempDir::new()?;
    let mem = SqliteMemory::new("sqlite", &dir.path().join("data"))?;
    mem.store("retry", "sample", MemoryCategory::Core, None)
        .await?;

    let stdout = reindex(&dir, "sqlite", &format!("custom:{}", server.uri()))?;
    server.verify().await;
    let missing: i64 = mem.connection().lock().query_row(
        "SELECT COUNT(*) FROM memories WHERE embedding IS NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(missing, 1);
    assert!(!stdout.contains("No embeddings to fill in"), "{stdout}");
    assert!(stdout.contains("Re-embedded 0 entries"), "{stdout}");
    Ok(())
}

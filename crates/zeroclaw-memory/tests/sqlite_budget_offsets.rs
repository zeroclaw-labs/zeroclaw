use anyhow::Result;
use rusqlite::params;
use zeroclaw_config::schema::{MemoryConfig, MemoryEvictOrder};
use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory, create_memory};

async fn check_budget(category: MemoryCategory, config: MemoryConfig) -> Result<()> {
    let mut config = MemoryConfig {
        backend: "sqlite".into(),
        hygiene_enabled: true,
        core_retention_days: 0,
        daily_retention_days: 0,
        ..config
    };
    for order in [MemoryEvictOrder::Oldest, MemoryEvictOrder::Value] {
        config.evict_order = order;
        let workspace = tempfile::tempdir()?;
        let memory = SqliteMemory::new("sqlite", workspace.path())?;
        // The clock went back. Both 06:10 UTC rows are newer than 05:50 UTC.
        // Insert the newest first so a millisecond tie cannot rely on row order.
        for (key, created_at) in [
            ("newest", "2026-11-01T01:10:00.123222-05:00"),
            ("middle", "2026-11-01T01:10:00.123111-05:00"),
            ("oldest", "2026-11-01T01:50:00-04:00"),
        ] {
            memory.store(key, "x", category.clone(), None).await?;
            memory.connection().lock().execute(
                "UPDATE memories SET created_at = ?1 WHERE key = ?2",
                params![created_at, key],
            )?;
        }
        drop(memory);

        let reopened = create_memory(&config, workspace.path(), None)?;
        let rows = reopened.list(Some(&category), None).await?;
        let keys: Vec<_> = rows.iter().map(|row| row.key.as_str()).collect();
        assert_eq!(keys, ["newest"], "{category:?}, {:?}", config.evict_order);
    }
    Ok(())
}

#[tokio::test]
async fn row_budgets_evict_the_oldest_instant() -> Result<()> {
    let config = MemoryConfig {
        core_max_rows: 1,
        daily_max_rows: 1,
        ..MemoryConfig::default()
    };
    check_budget(MemoryCategory::Core, config.clone()).await?;
    check_budget(MemoryCategory::Daily, config).await
}

#[tokio::test]
async fn byte_budget_evicts_the_oldest_instant() -> Result<()> {
    let config = MemoryConfig {
        core_max_bytes: 1,
        ..MemoryConfig::default()
    };
    check_budget(MemoryCategory::Core, config).await
}

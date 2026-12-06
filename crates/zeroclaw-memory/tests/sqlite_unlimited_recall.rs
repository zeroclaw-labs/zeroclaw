use rusqlite::Connection;
use zeroclaw_config::providers::RuntimeProfileRef;
use zeroclaw_config::schema::{AliasedAgentConfig, Config, RuntimeProfileConfig};
use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};

#[tokio::test]
async fn unlimited_runtime_profile_returns_ranked_keyword_matches() {
    let workspace = tempfile::tempdir().unwrap();
    let memory = SqliteMemory::new("default", workspace.path()).unwrap();
    for (key, content) in [
        ("specific", "release release release"),
        ("general", "a note on the release"),
        ("other", "a list of lunch ideas"),
    ] {
        memory
            .store(key, content, MemoryCategory::Core, None)
            .await
            .unwrap();
    }
    let normal = memory.recall("release", 1, None, None, None).await.unwrap();
    assert_eq!(normal.len(), 1);
    assert_eq!(normal[0].key, "specific");
    assert!((normal[0].score.unwrap() - 1.0).abs() < f64::EPSILON);

    let mut config = Config::default();
    config.runtime_profiles.insert(
        "all-matches".into(),
        RuntimeProfileConfig {
            memory_recall_limit: Some(0),
            ..Default::default()
        },
    );
    config.agents.insert(
        "default".into(),
        AliasedAgentConfig {
            runtime_profile: RuntimeProfileRef::new("all-matches"),
            ..Default::default()
        },
    );
    let recalled = memory
        .recall(
            "release",
            config.effective_memory_recall_limit("default"),
            None,
            None,
            None,
        )
        .await
        .expect("unlimited keyword recall must succeed");
    let keys: Vec<_> = recalled.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!(keys, ["specific", "general"]);
    assert!(recalled[0].score.unwrap() > recalled[1].score.unwrap());
    println!("finite recall kept its top match, unlimited recall returned {keys:?} in rank order");
}

#[tokio::test]
async fn keyword_recall_can_return_more_rows_than_sqlite_can_bind() {
    // SQLite's bundled build supports 32,766 bind parameters per statement.
    const MATCHES: usize = 33_000;
    let workspace = tempfile::tempdir().unwrap();
    let memory = SqliteMemory::new("default", workspace.path()).unwrap();
    // Bulk load valid rows into the real schema. The existing triggers index them.
    let conn = Connection::open(workspace.path().join("memory/brain.db")).unwrap();
    conn.execute(
        "WITH RECURSIVE numbers(n) AS (
             VALUES (1) UNION ALL SELECT n + 1 FROM numbers WHERE n < ?1
         )
         INSERT INTO memories (id, key, content, category, created_at, updated_at, agent_id)
         SELECT printf('00000000-0000-4000-8000-%012d', n), printf('note-%05d', n),
                'release plan', 'core', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                (SELECT id FROM agents WHERE alias = 'default')
         FROM numbers",
        [MATCHES],
    )
    .unwrap();
    drop(conn);

    let recalled = memory
        .recall("release", MATCHES, None, None, None)
        .await
        .expect("SQL bind parameter limit must not cap recall");
    assert_eq!(recalled.len(), MATCHES);
    assert!(recalled.iter().all(|entry| entry.score.is_some()));
    println!("keyword recall returned {} matching rows", recalled.len());
}

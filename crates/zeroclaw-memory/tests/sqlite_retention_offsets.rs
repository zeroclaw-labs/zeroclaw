use chrono::{Duration, FixedOffset, Local, Offset};
use rusqlite::{Connection, params};
use tempfile::TempDir;
use zeroclaw_config::schema::MemoryConfig;
use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory, hygiene};

#[tokio::test]
async fn sqlite_hygiene_prunes_by_age_across_timestamp_offsets() {
    let workspace = TempDir::new().unwrap();
    let memory = SqliteMemory::new("sqlite", workspace.path()).unwrap();
    let cutoff = Local::now() - Duration::days(1);
    let local_offset = cutoff.offset().fix().local_minus_utc();
    let ahead = (local_offset + 6 * 3_600).min(14 * 3_600);
    let behind = (local_offset - 6 * 3_600).max(-12 * 3_600);
    let mut fixtures = vec![(
        "expired_local_note",
        (cutoff - Duration::hours(8)).to_rfc3339(),
    )];
    let mut expected = Vec::new();

    // Near the edges of real UTC offsets, only one direction can have a
    // wall-clock time on the wrong side of the cutoff.
    if ahead - local_offset >= 3 * 3_600 {
        let offset = FixedOffset::east_opt(ahead).unwrap();
        fixtures.push((
            "expired_travel_note",
            (cutoff - Duration::hours(1))
                .with_timezone(&offset)
                .to_rfc3339(),
        ));
    }
    if local_offset - behind >= 3 * 3_600 {
        let offset = FixedOffset::east_opt(behind).unwrap();
        fixtures.push((
            "recent_travel_note",
            (cutoff + Duration::hours(1))
                .with_timezone(&offset)
                .to_rfc3339(),
        ));
        expected.push("recent_travel_note");
    }

    for (key, _) in &fixtures {
        memory
            .store(key, "A daily travel note", MemoryCategory::Daily, None)
            .await
            .unwrap();
    }
    let conn = Connection::open(workspace.path().join("memory/brain.db")).unwrap();
    for (key, timestamp) in fixtures {
        conn.execute(
            "UPDATE memories SET updated_at = ?1 WHERE key = ?2",
            params![timestamp, key],
        )
        .unwrap();
    }
    drop(conn);

    let config = MemoryConfig {
        hygiene_enabled: true,
        daily_retention_days: 1,
        ..MemoryConfig::default()
    };
    hygiene::run_if_due(&config, workspace.path()).unwrap();

    assert!(memory.get("expired_local_note").await.unwrap().is_none());
    let rows = memory
        .list(Some(&MemoryCategory::Daily), None)
        .await
        .unwrap();
    let remaining: Vec<_> = rows.iter().map(|row| row.key.as_str()).collect();
    assert_eq!(remaining, expected);
}

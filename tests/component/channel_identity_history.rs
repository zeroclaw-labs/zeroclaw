//! Standalone channels can remain idle indefinitely after capture is disabled.
use std::fs;
use std::time::Duration;
use tokio::process::Command;
use zeroclaw_config::policy::IDENTITY_HISTORY_DIR;

#[tokio::test]
async fn standalone_channels_expire_disabled_history_without_tool_activity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("config.toml"), "schema_version = 4\n").unwrap();
    let dir = root
        .join("data")
        .join(IDENTITY_HISTORY_DIR)
        .join("a".repeat(64));
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [dir.parent().unwrap(), &dir] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    // Opaque synthetic entries. Read the journal directly: a history API
    // would opportunistically prune it and mask missing startup maintenance.
    let journal = dir.join("versions.json");
    let entry = |id, time| {
        serde_json::json!({
            "file":"Soul", "id":id, "time":time, "encapsulated":"fixture", "sealed":"fixture"
        })
    };
    let recent = entry(2, chrono::Utc::now().timestamp());
    let state = serde_json::json!({
        "enabled":false, "recipient":"fixture", "next":3,
        "entries":[entry(1, 0), recent]
    });
    fs::write(&journal, state.to_string()).unwrap();
    let channel = |action: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
        cmd.env("ZEROCLAW_CONFIG_DIR", root)
            .env_remove("ZEROCLAW_DATA_DIR")
            .env_remove("ZEROCLAW_WORKSPACE")
            .args(["channel", action])
            .kill_on_drop(true);
        cmd
    };
    assert!(channel("list").output().await.unwrap().status.success());
    assert_eq!(fs::read_to_string(&journal).unwrap(), state.to_string());

    // With no model configured the supervisor waits for cancellation.
    let mut child = channel("start").spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            assert!(child.try_wait().unwrap().is_none());
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            if value["entries"] == serde_json::json!([recent]) {
                assert_eq!(value["enabled"], false);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("idle channel start should prune expired history");
    child.kill().await.unwrap();
}

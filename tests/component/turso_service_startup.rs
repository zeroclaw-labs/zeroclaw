use std::{fs, time::Duration};
use tokio::process::Command;

// Exercise the real binary: both the supervised daemon and the standalone
// gateway otherwise have recovery paths that can hide construction failures.
#[tokio::test]
async fn services_refuse_unavailable_turso_instead_of_booting_without_memory() {
    for service in [vec!["daemon"], vec!["gateway", "start"]] {
        let install = tempfile::tempdir().unwrap();
        let root = install.path();
        fs::write(
            root.join("config.toml"),
            r#"schema_version = 4
[memory]
backend = "turso"
embedding_provider = "none"
search_mode = "bm25"
[providers.models.custom.fixture]
uri = "http://127.0.0.1:1/v1"
model = "fixture"
[risk_profiles.guarded]
[agents.orchard]
model_provider = "custom.fixture"
risk_profile = "guarded"
[agents.orchard.memory]
backend = "turso"
"#,
        )
        .unwrap();
        let data = root.join("data");
        fs::create_dir(&data).unwrap();
        let obstruction = data.join("turso-memory");
        fs::write(&obstruction, b"not a store").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
        cmd.kill_on_drop(true)
            .current_dir(root)
            .env("HOME", root)
            .env("ZEROCLAW_CONFIG_DIR", root)
            .env_remove("ZEROCLAW_DATA_DIR")
            .arg("--config-dir")
            .arg(root)
            .args(&service)
            .args(["--host", "127.0.0.1", "--port", "0"]);
        let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
            .await
            .expect("service did not refuse startup")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = if cfg!(feature = "memory-turso") {
            "opening the configured Turso memory store"
        } else {
            "--features memory-turso"
        };
        assert!(
            !output.status.success() && stderr.contains(reason),
            "{service:?}: {stderr}"
        );
        assert_eq!(fs::read(&obstruction).unwrap(), b"not a store");
        assert!(!data.join("memory/brain.db").exists());
    }
}

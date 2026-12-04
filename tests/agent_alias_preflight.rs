use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn preflight(root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
        .arg("--config-dir")
        .arg(root)
        .args(["config", "check-agent-aliases", "--json"])
        .env_remove("ZEROCLAW_CONFIG_DIR")
        .output()
        .unwrap()
}

#[test]
fn preflight_sees_native_aliases_without_initializing_the_install() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "schema_version = 4\n\n[agents.\"审核助手\"]\n";
    fs::write(&path, original).unwrap();

    let result = preflight(dir.path());
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["status"], "incomplete");
    assert_eq!(report["agents"][0]["alias"], "审核助手");
    assert_eq!(report["agents"][0]["workspace_status"], "unverified");
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn preflight_finds_ambiguity_even_before_workspaces_exist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "schema_version = 4\n[agents.review]\n[agents.Review]\n",
    )
    .unwrap();
    let result = preflight(dir.path());
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["status"], "repair_required");
    let agents = report["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert!(
        agents
            .iter()
            .all(|agent| agent["workspace_status"] == "blocked")
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn preflight_does_not_create_an_install_for_a_missing_config() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("not-initialized");
    let result = preflight(&target);
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["status"], "incomplete");
    assert!(!target.exists());
}

#[test]
fn preflight_passes_a_materialized_legacy_alias_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("config.toml"),
        "schema_version = 4\n[agents._legacy]\n",
    )
    .unwrap();
    let workspace = dir.path().join("agents/_legacy/workspace");
    fs::create_dir_all(&workspace).unwrap();
    let result = preflight(dir.path());
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["status"], "pass");
    assert_eq!(report["agents"][0]["workspace_status"], "present");
    assert!(report["agents"][0]["portability"].is_string());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

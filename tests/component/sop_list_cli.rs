use std::path::Path;
use std::process::{Command, Output};

const VALID_MANIFEST: &str = "\
[sop]
name = 'healthy'
description = 'Loads normally'

[[triggers]]
type = 'manual'
";

/// A channel trigger without its required `channel` field.
const MISSING_CHANNEL_MANIFEST: &str = "\
[sop]
name = 'broken'
description = 'Does not load'

[[triggers]]
type = 'channel'
";

fn write_sop(root: &Path, dir: &str, manifest: &str) {
    let sop_dir = root.join("sops").join(dir);
    std::fs::create_dir_all(&sop_dir).unwrap();
    std::fs::write(sop_dir.join("SOP.toml"), manifest).unwrap();
    std::fs::write(
        sop_dir.join("SOP.md"),
        "## Steps\n\n1. **Check** - Look at the result.\n",
    )
    .unwrap();
}

fn sop_list(root: &Path) -> (Output, String) {
    std::fs::write(
        root.join("config.toml"),
        "schema_version = 4\nlocale = 'en'\n[sop]\nsops_dir = 'sops'\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zeroclaw"))
        .arg("--config-dir")
        .arg(root)
        .args(["sop", "list"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    (output, stdout)
}

fn assert_broken_sop_reported(output: &Output, stdout: &str) {
    let failure = stdout
        .lines()
        .find(|line| line.contains("broken") && line.contains("failed to load"))
        .unwrap_or_else(|| panic!("the unloadable SOP is not listed: {stdout}"));
    assert!(failure.contains("TOML parse error"), "{failure}");
    assert!(stdout.contains("missing field `channel`"), "{stdout}");
    assert!(!output.status.success(), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("1 SOP(s) failed to load."), "{stderr}");
}

#[test]
fn sop_list_reports_a_manifest_that_does_not_parse() {
    let root = tempfile::tempdir().unwrap();
    write_sop(root.path(), "broken", MISSING_CHANNEL_MANIFEST);

    let (output, stdout) = sop_list(root.path());

    assert_broken_sop_reported(&output, &stdout);
    assert!(!stdout.contains("No SOPs found"), "{stdout}");
}

#[test]
fn sop_list_still_lists_healthy_sops_next_to_a_broken_one() {
    let root = tempfile::tempdir().unwrap();
    write_sop(root.path(), "healthy", VALID_MANIFEST);
    write_sop(root.path(), "broken", MISSING_CHANNEL_MANIFEST);

    let (output, stdout) = sop_list(root.path());

    assert!(stdout.contains("Loaded SOPs (1)"), "{stdout}");
    assert!(stdout.contains("Loads normally"), "{stdout}");
    assert_broken_sop_reported(&output, &stdout);
}

#[test]
fn sop_list_succeeds_when_nothing_failed_to_load() {
    let root = tempfile::tempdir().unwrap();
    let (output, stdout) = sop_list(root.path());
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("No SOPs found"), "{stdout}");

    write_sop(root.path(), "healthy", VALID_MANIFEST);
    let (output, stdout) = sop_list(root.path());
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("Loaded SOPs (1)"), "{stdout}");
}

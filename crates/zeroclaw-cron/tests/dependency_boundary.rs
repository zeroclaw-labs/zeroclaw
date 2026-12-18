//! Keep cron independent of the transitional holding crate.
use std::process::Command;

#[test]
fn cron_does_not_depend_on_runtime() {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "tree",
            "--offline",
            "--locked",
            "-p",
            "zeroclaw-cron",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .expect("cargo tree must run");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).unwrap();
    assert!(
        !tree
            .lines()
            .any(|line| line.starts_with("zeroclaw-runtime ")),
        "cron dependency closure must not include zeroclaw-runtime"
    );
}

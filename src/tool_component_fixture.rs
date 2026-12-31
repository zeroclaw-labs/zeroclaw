//! Test-only builder shared by the CLI and its component tests.
use std::fs;
use std::process::Command;
use std::sync::OnceLock;

pub(crate) fn wasm() -> &'static [u8] {
    static FIXTURE: OnceLock<Vec<u8>> = OnceLock::new();
    FIXTURE.get_or_init(|| build_wasm("plugin-load-check-fixture", &[]))
}

pub(crate) fn build_wasm(target_name: &str, extra_args: &[&str]) -> Vec<u8> {
    // Both test binaries live in <target>/<profile>/deps. Give nested Cargo
    // its own target so it never waits on the outer build.
    let exe = std::env::current_exe().expect("test binary path");
    let target = exe
        .ancestors()
        .nth(3)
        .expect("test binary under <target>/<profile>/deps/")
        .join("tmp")
        .join(target_name);
    fs::create_dir_all(&target).expect("create fixture target directory");

    // Nextest runs cases in separate processes. Cargo drops its build lock
    // before we can read the component, and another build can replace it.
    // Keep our own lock through the read, then use only the snapshot.
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(target.join("fixture.lock"))
        .expect("open fixture lock");
    lock.lock().expect("lock fixture build and read");
    // Each CLI invocation compiles the component again with Cranelift.
    // Optimize the guest once so every invocation has less Wasm to compile.
    let status = Command::new(env!("CARGO"))
        .current_dir(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/crates/zeroclaw-plugins/tests/fixtures/tool-fixture"
        ))
        .args([
            "build",
            "--release",
            "--locked",
            "--quiet",
            "--package",
            "zeroclaw-tool-plugin-fixture",
            "--target",
            "wasm32-wasip2",
            "--target-dir",
        ])
        .arg(&target)
        .args(extra_args)
        .status()
        .expect("run Cargo for the tool component fixture");
    assert!(
        status.success(),
        "tool fixture must build; install the wasm32-wasip2 target"
    );
    fs::read(target.join("wasm32-wasip2/release/zeroclaw_tool_plugin_fixture.wasm"))
        .expect("read the built tool component")
}

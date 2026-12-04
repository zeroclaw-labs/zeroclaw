//! `zeroclaw-desktop-proto` is the private wire contract between ZeroClaw's
//! `computer_use` client and platform desktop sidecar binaries (RFC #6909,
//! tracker #11015). It must remain a serde-only leaf crate with zero
//! dependencies on `zeroclaw-runtime` or OS GUI/accessibility frameworks.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const MANIFEST: &str = "crates/zeroclaw-desktop-proto/Cargo.toml";

const ALLOWED_DEPENDENCIES: &[&str] = &["serde", "serde_json", "thiserror"];

fn read_manifest(relative: &str) -> toml::Table {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .parse()
        .unwrap_or_else(|e| panic!("{relative} is valid TOML: {e}"))
}

fn dependency_names(manifest: &toml::Table, table: &str) -> BTreeSet<String> {
    manifest
        .get(table)
        .and_then(|t| t.as_table())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn desktop_proto_depends_only_on_serde_leaf_crates() {
    let manifest = read_manifest(MANIFEST);
    let allowed: BTreeSet<&str> = ALLOWED_DEPENDENCIES.iter().copied().collect();
    for table in ["dependencies", "build-dependencies"] {
        for dep in dependency_names(&manifest, table) {
            assert!(
                allowed.contains(dep.as_str()),
                "zeroclaw-desktop-proto [{table}] declares `{dep}`, which is outside its allow-list. \
                 Keep the wire contract a serde-only leaf with no runtime or OS GUI dependencies."
            );
        }
    }
    assert!(
        manifest.get("target").is_none(),
        "zeroclaw-desktop-proto must not declare target-specific dependencies"
    );
}

#[test]
fn desktop_proto_stays_out_of_coordinated_release_until_wired() {
    let manifest = read_manifest(MANIFEST);
    let publish = manifest
        .get("package")
        .and_then(|p| p.get("publish"))
        .and_then(|v| v.as_bool());
    assert_eq!(
        publish,
        Some(false),
        "zeroclaw-desktop-proto is experimental and not yet in the root dependency closure; keep publish = false until wired"
    );
}

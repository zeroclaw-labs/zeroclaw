//! Enforces the public-consumer dependency closure and generic construction boundary.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap()
        .to_path_buf()
}

// Count balanced blocks after a function signature. Rust formatting/line numbers
// do not affect this check; concrete construction cannot be waved through by a
// retained manifest edge. Known entry bodies use balanced braces in literals too.
fn function<'a>(source: &'a str, name: &str) -> &'a str {
    let marker = format!("fn {name}(");
    let start = source
        .find(&marker)
        .unwrap_or_else(|| panic!("missing boundary function {name}"));
    let open = start + source[start..].find('{').unwrap();
    let mut depth = 0;
    for (offset, character) in source[open..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &source[open..=open + offset];
        }
    }
    panic!("unclosed boundary function {name}");
}

#[test]
fn dependency_boundary() {
    let root = root();
    let output = Command::new(env!("CARGO"))
        .current_dir(&root)
        .args([
            "metadata",
            "--format-version=1",
            "--no-deps",
            "--offline",
            "--locked",
        ])
        .output()
        .expect("native Cargo metadata must run");
    assert!(
        output.status.success(),
        "Cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    let package = |name: &str| packages.iter().find(|p| p["name"] == name).unwrap();
    let consumer = package("runtime-composition-consumer");
    let permitted: BTreeSet<&str> = [
        "zeroclaw-kernel",
        "zeroclaw-api",
        "zeroclaw-config",
        "anyhow",
        "async-trait",
        "serde_json",
        "tempfile",
        "tokio",
    ]
    .into_iter()
    .collect();
    for dependency in consumer["dependencies"].as_array().unwrap() {
        let name = dependency["name"].as_str().unwrap();
        assert!(
            permitted.contains(name),
            "consumer imported implementation crate {name}"
        );
        assert!(
            !dependency["features"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "test-util"),
            "consumer enabled private test-util"
        );
        if name == "zeroclaw-kernel" {
            assert_eq!(
                dependency["uses_default_features"], false,
                "consumer must prove the public kernel contract alone"
            );
        }
    }
    // The direct-edge policy below is not enough: a new intermediate crate must
    // not pull the transitional holding crate back into the kernel either.
    let tree = Command::new(env!("CARGO"))
        .current_dir(&root)
        .args([
            "tree",
            "--offline",
            "--locked",
            "-p",
            "zeroclaw-kernel",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .output()
        .expect("Cargo dependency tree must run");
    assert!(
        tree.status.success(),
        "Cargo tree failed: {}",
        String::from_utf8_lossy(&tree.stderr)
    );
    let tree = String::from_utf8(tree.stdout).unwrap();
    assert!(
        !tree
            .lines()
            .any(|line| line.starts_with("zeroclaw-runtime ")),
        "kernel dependency closure includes the transitional holding crate"
    );

    let policy: Value =
        serde_json::from_str(include_str!("../retained-dependencies.json")).unwrap();
    let kernel = package("zeroclaw-kernel");
    let mut observed = BTreeMap::<String, BTreeSet<String>>::new();
    for dependency in kernel["dependencies"].as_array().unwrap() {
        let name = dependency["name"].as_str().unwrap();
        if !name.starts_with("zeroclaw-") || dependency["kind"] == "dev" {
            continue;
        }
        let kind = dependency["kind"].as_str().unwrap_or("normal");
        let retained = &policy[kind][name];
        assert!(
            retained.is_object(),
            "unapproved kernel {kind} dependency {name}"
        );
        let owner = retained["owner"].as_str().unwrap();
        assert!(
            root.join(owner).is_file(),
            "retained owner is not active: {owner}"
        );
        let reason = retained["reason"].as_str().unwrap();
        assert!(
            reason.len() >= 50,
            "retained edge {name} has no concrete explanation"
        );
        println!("retained {kind} {name}: {owner}: {reason}");
        observed.entry(kind.into()).or_default().insert(name.into());
    }
    for kind in ["normal", "build"] {
        let expected: BTreeSet<String> =
            policy[kind].as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            observed.remove(kind).unwrap_or_default(),
            expected,
            "retained {kind} policy drift"
        );
    }
    // The coordinator may use canonical logging, blocking-task scheduling,
    // and tool-call parsing, but must not close a runtime cycle or import
    // concrete storage, provider, channel, or tool factories.
    // The kernel must not regain the transitional runtime crate through a
    // direct dependency. Other implementation edges remain explicitly listed
    // in the retained policy until their extraction PR lands.
    for dependency in package("zeroclaw-kernel")["dependencies"]
        .as_array()
        .unwrap()
    {
        let name = dependency["name"].as_str().unwrap();
        if name.starts_with("zeroclaw-") && dependency["kind"] != "dev" {
            assert!(
                matches!(
                    name,
                    "zeroclaw-api"
                        | "zeroclaw-config"
                        | "zeroclaw-log"
                        | "zeroclaw-spawn"
                        | "zeroclaw-tool-call-parser"
                ),
                "kernel imported implementation crate {name}"
            );
        }
        assert_ne!(
            name, "zeroclaw-runtime",
            "kernel imported the transitional runtime crate"
        );
    }
    let forbidden = [
        "tools::all_tools_",
        "zeroclaw_providers::create_",
        "providers::create_",
        "zeroclaw_memory::create_",
        "RuntimeCapabilities::config_backed",
        "Tool::new",
        "CLI_CHANNEL_FN.get",
        "load_peripheral_tools(",
    ];
    // Only the legacy process_message adapter still constructs a config-backed
    // set inside a checked boundary. The agent runner receives its source.
    const ADAPTER: &str = "letcapabilities=capabilities.unwrap_or_else(||RuntimeCapabilities::config_backed(&config));";
    let boundaries = [
        (
            "crates/zeroclaw-kernel/src/agent/loop_.rs",
            "run_with_capability_source",
        ),
        (
            "crates/zeroclaw-kernel/src/agent/loop_.rs",
            "process_message_inner",
        ),
        (
            "crates/zeroclaw-kernel/src/agent/agent.rs",
            "build_with_capabilities",
        ),
        (
            "crates/zeroclaw-kernel/src/agent/turn/mod.rs",
            "assemble_owned_execution_with_capabilities",
        ),
        (
            "crates/zeroclaw-kernel/src/tools/delegate.rs",
            "independent_agentic_tools_for_target_from_config",
        ),
    ];
    let mut violations = Vec::new();
    for (path, name) in boundaries {
        let source = std::fs::read_to_string(root.join(path)).unwrap();
        let body = function(&source, name);
        let compact: String = body
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        assert!(
            compact.matches(ADAPTER).count() <= 1,
            "{path}::{name}: more than one config-backed adapter statement"
        );
        let compact = if name == "process_message_inner" {
            compact.replacen(ADAPTER, "", 1)
        } else {
            compact
        };
        for constructor in forbidden {
            if compact.contains(constructor) {
                violations.push(format!("{path}::{name}: {constructor}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "generic construction boundary violated (retained compatibility edges are not waivers):\n{}",
        violations.join("\n")
    );

    // Concrete provider and memory construction moved to the application crate.
    // The kernel composition module may register a factory; it must not build
    // those capabilities itself. The test-only historical recipe is excluded.
    let composition =
        std::fs::read_to_string(root.join("crates/zeroclaw-kernel/src/composition.rs")).unwrap();
    for constructor in ["zeroclaw_providers::create_", "zeroclaw_memory::create_"] {
        assert!(
            !composition.contains(constructor),
            "composition.rs constructs concrete capabilities via {constructor}"
        );
    }
    for entry in std::fs::read_dir(root.join("crates/zeroclaw-kernel/src/composition")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs")
            || name == "config_backed_test.rs"
            || name == "supplied_only_traps.rs"
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for constructor in ["zeroclaw_providers::create_", "zeroclaw_memory::create_"] {
            assert!(
                !text.contains(constructor),
                "{name} constructs concrete capabilities via {constructor}"
            );
        }
    }
}

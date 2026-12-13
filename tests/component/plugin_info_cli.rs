//! Exit-code contract of `zeroclaw plugin info` and `plugin list --verify`,
//! through the real binary.
//!
//! A script that asks about a plugin must be able to branch on the exit code:
//! zero means the plugin is installed and loads here, non-zero means it does
//! not (missing, or refused by this host). `plugin list --verify` is a report,
//! not a check: it names the failure on the row and exits zero either way,
//! and plain `plugin list` never runs the load check at all.
//!
//! It also pins how `config set` takes an installed package's settings: as
//! given for a property the package's schema declares without `x-secret`, and
//! as masked input otherwise.

use std::process::{Command, Output};

fn run_zeroclaw(config_dir: &std::path::Path, args: &[&str]) -> Output {
    let bin = env!("CARGO_BIN_EXE_zeroclaw");
    Command::new(bin)
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("RUST_LOG", "off")
        .args(args)
        .output()
        .expect("run zeroclaw")
}

fn throwaway_config_dir() -> tempfile::TempDir {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    std::fs::write(
        config_dir.path().join("config.toml"),
        "schema_version = 4\n",
    )
    .expect("write config");
    config_dir
}

#[test]
fn plugin_info_on_an_unknown_name_exits_non_zero_and_names_it() {
    let config_dir = throwaway_config_dir();
    let out = run_zeroclaw(config_dir.path(), &["plugin", "info", "no-such-plugin"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "an unknown plugin must not exit 0: {combined}"
    );
    assert!(
        combined.contains("no-such-plugin"),
        "the failure must name the plugin asked about: {combined}"
    );
}

#[test]
fn plugin_list_with_nothing_installed_still_exits_zero() {
    // The control: listing is a report, not a check, and stays zero.
    let config_dir = throwaway_config_dir();
    let out = run_zeroclaw(config_dir.path(), &["plugin", "list"]);
    assert!(
        out.status.success(),
        "plugin list must exit 0 with nothing installed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The instance key of `package`'s default tool binding, derived the way the
/// host derives it.
fn tool_instance_key(package: &str) -> String {
    let manifest: zeroclaw::plugins::PluginManifest = toml::from_str(&format!(
        "name = \"{package}\"\nversion = \"1.0.0\"\ncapabilities = [\"tool\"]\n"
    ))
    .expect("manifest");
    zeroclaw::plugins::instance::PluginInstanceScope::for_package_binding(
        &manifest,
        zeroclaw::plugins::PluginCapability::Tool,
        std::iter::empty(),
    )
    .expect("scope")
    .id()
    .config_entry_key()
    .expect("key")
}

/// A config dir with one installed package, `chat-bridge`, whose schema
/// declares a plain `guild_ids` and an `x-secret` `bot_token`, and two
/// `[[plugins.entries]]` rows: the package's tool row, and the tool row of
/// `not-installed`, a package no plugins directory holds.
fn config_dir_with_a_configurable_installed_plugin() -> (tempfile::TempDir, String, String) {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let plugins_dir = config_dir.path().join("plugins");
    let plugin_dir = plugins_dir.join("chat-bridge");
    std::fs::create_dir_all(&plugin_dir).expect("create the installed plugin dir");
    std::fs::write(
        plugin_dir.join("manifest.toml"),
        r#"name = "chat-bridge"
version = "1.0.0"
wasm_path = "plugin.wasm"
capabilities = ["tool"]
permissions = ["config_read"]

[config_schema]
type = "object"
additionalProperties = false

[config_schema.properties.guild_ids]
type = "array"

[config_schema.properties.bot_token]
type = "string"
x-secret = true
"#,
    )
    .expect("write manifest");
    std::fs::write(plugin_dir.join("plugin.wasm"), b"\0asm").expect("write component");
    let installed = tool_instance_key("chat-bridge");
    let not_installed = tool_instance_key("not-installed");
    let plugins_dir = plugins_dir.to_str().expect("utf-8 temp path");
    assert!(
        !plugins_dir.contains('\''),
        "a TOML literal string cannot carry a single quote: {plugins_dir}"
    );
    std::fs::write(
        config_dir.path().join("config.toml"),
        format!(
            "schema_version = 4\n\n[plugins]\nplugins_dir = '{plugins_dir}'\n\n\
             [[plugins.entries]]\nname = \"{installed}\"\n\n\
             [[plugins.entries]]\nname = \"{not_installed}\"\n"
        ),
    )
    .expect("write config");
    (config_dir, installed, not_installed)
}

/// The names of the `config` values the `[[plugins.entries]]` row `key` holds
/// on disk. The values themselves are encrypted.
fn config_names_on_disk(config_dir: &std::path::Path, key: &str) -> Vec<String> {
    let raw = std::fs::read_to_string(config_dir.join("config.toml")).expect("read config");
    let doc: toml::Table = toml::from_str(&raw).expect("saved config is TOML");
    doc["plugins"]["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["name"].as_str() == Some(key))
        .and_then(|entry| entry.get("config"))
        .and_then(toml::Value::as_table)
        .map(|config| config.keys().cloned().collect())
        .unwrap_or_default()
}

/// `config set` without a terminal: a setting the installed package declares
/// without `x-secret` takes the value given on the command line, and is still
/// stored encrypted.
#[test]
fn config_set_takes_a_plain_plugin_setting_as_given_without_a_terminal() {
    let (config_dir, key, _) = config_dir_with_a_configurable_installed_plugin();
    let path = format!("plugins.entries.{key}.config.guild_ids");
    let value = r#"["918273645546372819"]"#;
    let out = run_zeroclaw(config_dir.path(), &["config", "set", &path, value]);
    let text = combined(&out);
    assert!(
        out.status.success(),
        "a plain setting is set as given: {text}"
    );
    assert!(
        !text.contains("masked input"),
        "a plain setting is not secret input: {text}"
    );
    assert_eq!(config_names_on_disk(config_dir.path(), &key), ["guild_ids"]);
    let raw = std::fs::read_to_string(config_dir.path().join("config.toml")).expect("read config");
    assert!(
        !raw.contains("918273645546372819"),
        "the value is encrypted at rest like every plugin config value: {raw}"
    );
}

/// An `x-secret` setting, and a setting on a row no installed package owns,
/// stay secret input: a value on the command line is not taken, and without
/// a terminal nothing is set.
#[test]
fn config_set_keeps_secret_and_unknown_plugin_settings_as_masked_input() {
    let (config_dir, key, not_installed) = config_dir_with_a_configurable_installed_plugin();
    for (row, name) in [(&key, "bot_token"), (&not_installed, "guild_ids")] {
        let path = format!("plugins.entries.{row}.config.{name}");
        let out = run_zeroclaw(
            config_dir.path(),
            &["config", "set", &path, "fixture-value"],
        );
        let text = combined(&out);
        assert!(!out.status.success(), "{path} needs a terminal: {text}");
        assert!(text.contains("masked input"), "{path}: {text}");
        assert!(
            config_names_on_disk(config_dir.path(), row).is_empty(),
            "{path}"
        );
    }
}

/// The stable head of the loader's error chain for bytes that are not a WASM
/// component; the same text the in-process verifier tests pin.
const LOAD_FAILURE_CAUSE: &str = "failed to load WASM component";

/// A config dir whose plugins dir holds one installed package, `broken-fixture`,
/// whose component file is not a WASM component. Discovery admits it (the
/// manifest is well-formed and signatures are `disabled` by default), so the
/// only thing wrong with it is that it does not load.
fn config_dir_with_a_broken_installed_plugin() -> tempfile::TempDir {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let plugins_dir = config_dir.path().join("plugins");
    let plugin_dir = plugins_dir.join("broken-fixture");
    std::fs::create_dir_all(&plugin_dir).expect("create the installed plugin dir");
    std::fs::write(
        plugin_dir.join("manifest.toml"),
        r#"name = "broken-fixture"
version = "0.0.0"
wasm_path = "broken-fixture.wasm"
capabilities = ["tool"]
permissions = []
"#,
    )
    .expect("write manifest");
    std::fs::write(
        plugin_dir.join("broken-fixture.wasm"),
        b"not a wasm component",
    )
    .expect("write the non-component");
    let plugins_dir = plugins_dir.to_str().expect("utf-8 temp path");
    assert!(
        !plugins_dir.contains('\''),
        "a TOML literal string cannot carry a single quote: {plugins_dir}"
    );
    std::fs::write(
        config_dir.path().join("config.toml"),
        format!("schema_version = 4\n\n[plugins]\nplugins_dir = '{plugins_dir}'\n"),
    )
    .expect("write config");
    config_dir
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A config dir whose plugins dir holds one unsigned package under a strict
/// signature policy. The package is present on disk even though discovery
/// refuses it before component admission.
fn config_dir_with_a_strict_unsigned_plugin() -> tempfile::TempDir {
    let config_dir = tempfile::tempdir().expect("temp config dir");
    let plugins_dir = config_dir.path().join("plugins");
    let plugin_dir = plugins_dir.join("unsigned-fixture");
    std::fs::create_dir_all(&plugin_dir).expect("create the installed plugin dir");
    std::fs::write(
        plugin_dir.join("manifest.toml"),
        r#"name = "unsigned-fixture"
version = "0.1.0"
description = "An unsigned fixture"
wasm_path = "plugin.wasm"
capabilities = ["tool"]
permissions = []
"#,
    )
    .expect("write manifest");
    std::fs::write(plugin_dir.join("plugin.wasm"), b"\0asm").expect("write component");
    let plugins_dir = plugins_dir.to_str().expect("utf-8 temp path");
    assert!(
        !plugins_dir.contains('\''),
        "a TOML literal string cannot carry a single quote: {plugins_dir}"
    );
    std::fs::write(
        config_dir.path().join("config.toml"),
        format!(
            "schema_version = 4\n\n[plugins]\nplugins_dir = '{plugins_dir}'\n\n\
             [plugins.security]\nsignature_mode = \"strict\"\n"
        ),
    )
    .expect("write config");
    config_dir
}

#[test]
fn plugin_info_on_a_strict_refused_package_names_the_policy_and_exits_non_zero() {
    let config_dir = config_dir_with_a_strict_unsigned_plugin();
    let out = run_zeroclaw(config_dir.path(), &["plugin", "info", "unsigned-fixture"]);
    let text = combined(&out);
    assert!(
        !out.status.success(),
        "a package present but refused by trust policy must not exit 0: {text}"
    );
    for expected in [
        "unsigned-fixture",
        "unsigned",
        "signature_mode = strict",
        "not loaded",
    ] {
        assert!(
            text.contains(expected),
            "plugin info must contain {expected:?}: {text}"
        );
    }
    assert!(
        !text.contains("not found"),
        "a package present on disk is not missing: {text}"
    );
}

#[test]
fn plugin_list_verify_lists_a_strict_refused_package_with_its_refusal() {
    let config_dir = config_dir_with_a_strict_unsigned_plugin();
    let out = run_zeroclaw(config_dir.path(), &["plugin", "list", "--verify"]);
    let text = combined(&out);
    assert!(
        out.status.success(),
        "plugin list --verify remains a report: {text}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| {
            line.contains("unsigned-fixture")
                && line.contains("not loaded")
                && line.contains("unsigned")
        }),
        "the verified row must name the package and its trust refusal: {text}"
    );
    assert!(
        !text.contains("No plugins installed."),
        "a package present on disk is not an empty installation: {text}"
    );
}

#[test]
fn plugin_info_on_an_installed_component_that_does_not_load_exits_non_zero_and_says_why() {
    let config_dir = config_dir_with_a_broken_installed_plugin();
    let out = run_zeroclaw(config_dir.path(), &["plugin", "info", "broken-fixture"]);
    let text = combined(&out);
    assert!(
        !out.status.success(),
        "an installed plugin that does not load must not exit 0: {text}"
    );
    assert!(
        text.contains("broken-fixture"),
        "the verdict must name the plugin: {text}"
    );
    assert!(
        text.contains(LOAD_FAILURE_CAUSE),
        "the verdict must carry the loader's cause: {text}"
    );
}

#[test]
fn plugin_list_verify_names_the_failure_and_exits_zero_while_plain_list_stays_a_catalog() {
    let config_dir = config_dir_with_a_broken_installed_plugin();

    let verified = run_zeroclaw(config_dir.path(), &["plugin", "list", "--verify"]);
    let verified_text = combined(&verified);
    assert!(
        verified.status.success(),
        "plugin list --verify is a report and exits 0 even with a failure on it: {verified_text}"
    );
    let stdout = String::from_utf8_lossy(&verified.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("broken-fixture") && line.contains(LOAD_FAILURE_CAUSE)),
        "the verified row must carry the plugin's name and its load failure: {verified_text}"
    );

    let plain = run_zeroclaw(config_dir.path(), &["plugin", "list"]);
    let plain_text = combined(&plain);
    assert!(
        plain.status.success(),
        "plain plugin list exits 0: {plain_text}"
    );
    assert!(
        plain_text.contains("broken-fixture"),
        "the catalog still lists the installed package: {plain_text}"
    );
    assert!(
        !plain_text.contains(LOAD_FAILURE_CAUSE),
        "plain plugin list never runs the load check: {plain_text}"
    );
}

/// A tool whose configuration the runtime refuses, through the real binary:
/// the in-tree tool component installed under a manifest with no
/// `config_schema`, beside a `[[plugins.entries]]` row that still holds a
/// value. It needs the component to instantiate, so it builds the fixture.
#[cfg(feature = "plugins-wasm-cranelift")]
mod refused_configuration {
    use super::{combined, run_zeroclaw};
    use std::path::{Path, PathBuf};

    /// The runtime's reason for refusing values handed to a package without
    /// a `config_schema`. Like a load failure's cause, it is not translated.
    const NO_SCHEMA_REFUSAL: &str = "has configured values but declares no config_schema";

    const MANIFEST: &str = "name = \"tool-fixture\"\nversion = \"0.0.0\"\n\
                            wasm_path = \"tool-fixture.wasm\"\ncapabilities = [\"tool\"]\n\
                            permissions = []\n";

    /// The in-tree tool component, built once per test process into its own
    /// target directory, as the binary's own load-check tests build it.
    fn fixture_wasm() -> PathBuf {
        static FIXTURE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        FIXTURE
            .get_or_init(|| {
                let target_dir = std::env::current_exe()
                    .expect("test binary path")
                    .ancestors()
                    .nth(3)
                    .expect("test binary should sit under <target>/<profile>/deps/")
                    .join("tmp/plugin-load-check-fixture");
                let status = std::process::Command::new(env!("CARGO"))
                    .current_dir(
                        Path::new(env!("CARGO_MANIFEST_DIR"))
                            .join("crates/zeroclaw-plugins/tests/fixtures/tool-fixture"),
                    )
                    .args(["build", "--locked", "--quiet", "--package"])
                    .args(["zeroclaw-tool-plugin-fixture", "--target", "wasm32-wasip2"])
                    .arg("--target-dir")
                    .arg(&target_dir)
                    .status()
                    .expect("run Cargo for the tool component fixture");
                assert!(
                    status.success(),
                    "tool fixture must build; install the wasm32-wasip2 target"
                );
                let wasm = target_dir.join("wasm32-wasip2/debug/zeroclaw_tool_plugin_fixture.wasm");
                assert!(wasm.is_file(), "tool fixture WASM was not produced");
                wasm
            })
            .clone()
    }

    /// The key of the package's tool row, derived the way the host derives it.
    fn tool_row_key() -> String {
        let manifest: zeroclaw::plugins::PluginManifest =
            toml::from_str(MANIFEST).expect("manifest");
        zeroclaw::plugins::instance::PluginInstanceScope::for_package_binding(
            &manifest,
            zeroclaw::plugins::PluginCapability::Tool,
            std::iter::empty(),
        )
        .expect("scope")
        .id()
        .config_entry_key()
        .expect("key")
    }

    /// Write the config: the plugins dir, and the tool row, holding `values`.
    fn write_config(config_dir: &Path, values: &str) {
        let plugins_dir = config_dir.join("plugins");
        let plugins_dir = plugins_dir.to_str().expect("utf-8 temp path");
        assert!(
            !plugins_dir.contains('\''),
            "a TOML literal string cannot carry a single quote: {plugins_dir}"
        );
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "schema_version = 4\n\n[plugins]\nplugins_dir = '{plugins_dir}'\n\n\
                 [[plugins.entries]]\nname = \"{}\"\n\n[plugins.entries.config]\n{values}",
                tool_row_key()
            ),
        )
        .expect("write config");
    }

    /// `plugin info` exits non-zero and names the refusal and the row, and
    /// `plugin list --verify` reports it on the row and exits zero. With the
    /// value gone the same package loads and `plugin info` exits zero.
    #[test]
    fn a_tool_whose_configuration_the_runtime_refuses_does_not_load() {
        let config_dir = tempfile::tempdir().expect("temp config dir");
        let package = config_dir.path().join("plugins/tool-fixture");
        std::fs::create_dir_all(&package).expect("create the installed plugin dir");
        std::fs::write(package.join("manifest.toml"), MANIFEST).expect("write manifest");
        std::fs::copy(fixture_wasm(), package.join("tool-fixture.wasm")).expect("copy component");
        write_config(config_dir.path(), "label = \"masked\"\n");

        let info = run_zeroclaw(config_dir.path(), &["plugin", "info", "tool-fixture"]);
        let info_text = combined(&info);
        assert!(
            !info.status.success(),
            "plugin info must exit non-zero: {info_text}"
        );
        assert!(
            info_text.contains(NO_SCHEMA_REFUSAL) && info_text.contains(&tool_row_key()),
            "plugin info names the refusal and the row: {info_text}"
        );

        let list = run_zeroclaw(config_dir.path(), &["plugin", "list", "--verify"]);
        let list_text = combined(&list);
        assert!(
            list.status.success(),
            "plugin list --verify is a report: {list_text}"
        );
        assert!(
            String::from_utf8_lossy(&list.stdout)
                .lines()
                .any(|line| line.contains("tool-fixture") && line.contains(NO_SCHEMA_REFUSAL)),
            "the verified row names the refusal: {list_text}"
        );

        write_config(config_dir.path(), "");
        let info = run_zeroclaw(config_dir.path(), &["plugin", "info", "tool-fixture"]);
        assert!(
            info.status.success(),
            "without the value the package loads: {}",
            combined(&info)
        );
    }
}

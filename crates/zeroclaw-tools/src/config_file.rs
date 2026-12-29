//! Re-reading `config.toml` from a tool at call time.
//!
//! The file has one loader, the migration chain in
//! [`zeroclaw_config::migration`]. The daemon builds its running config with
//! it and leaves the file on disk as it was, so the file a daemon is serving
//! from may still be an older schema version, may hold retired or capped
//! keys, or may hold a broken section the loader skipped. A plain typed parse
//! of that file fails, or reads values the daemon does not hold, so every tool
//! that re-reads it goes through the loader:
//!
//! - A tool that saves what it read uses the strict
//!   [`migrate_to_current`](zeroclaw_config::migration::migrate_to_current),
//!   so it never acts on a load that skipped a broken section, and writes
//!   only the paths it changed with `save_dirty`: a full save rewrites the
//!   file from the typed value and drops every key the schema does not know.
//! - A tool that only reads one top-level section uses
//!   [`parse_for_section`]: a broken section elsewhere does not stop it, as it
//!   does not stop the daemon, but a broken copy of the section it reads, or
//!   of a section every read depends on, is an error rather than a silent
//!   default.
//!
//! The scan test below walks every source file of the crate and keeps typed
//! parses of `Config` out of all of them.

use zeroclaw_config::migration::{
    WHOLE_CONFIG_SENTINEL, migrate_to_current, migrate_to_current_salvaged,
};
use zeroclaw_config::schema::Config;

/// Sections every read depends on besides the one it reads: `[secrets]`
/// decides how a stored value is decrypted, `[proxy]` which route an
/// outbound request may take. A load that dropped either serves its default
/// in its place.
const SECTIONS_EVERY_READ_NEEDS: [&str; 2] = ["secrets", "proxy"];

/// Whether dropped config path `path` is top-level `section` or lies in it.
fn is_in_section(path: &str, section: &str) -> bool {
    path.strip_prefix(section)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// Build the `Config` a tool reads top-level `section` from, out of the
/// `contents` of `config.toml`.
///
/// A file the strict loader accepts is returned as it loads. Otherwise the
/// file is loaded the way the daemon loads it, skipping broken sections, and
/// the result is used only if `section`, `[secrets]` and `[proxy]` all
/// survived. Secrets are returned as stored; decrypting them is the caller's
/// job.
pub(crate) fn parse_for_section(contents: &str, section: &str) -> anyhow::Result<Config> {
    let strict_error = match migrate_to_current(contents) {
        Ok(config) => return Ok(config),
        Err(error) => error,
    };

    // A file that is not TOML has no section to salvage. The salvaging
    // loader would also log the parser's message, which quotes the offending
    // line, and that line is often the credential the caller is reading.
    if toml::from_str::<toml::Value>(contents).is_err() {
        return Err(strict_error);
    }

    let load = migrate_to_current_salvaged(contents);
    let mut dropped = load.dropped.iter().chain(&load.dropped_security);
    if dropped
        .clone()
        .any(|path| path == WHOLE_CONFIG_SENTINEL || is_in_section(path, section))
    {
        return Err(strict_error.context(format!("config section `{section}` does not load")));
    }
    if let Some(path) = dropped.find(|path| {
        SECTIONS_EVERY_READ_NEEDS
            .iter()
            .any(|needed| is_in_section(path, needed))
    }) {
        return Err(strict_error.context(format!(
            "config section `{path}` does not load, and reading `{section}` depends on it"
        )));
    }
    Ok(load.config)
}

/// Read the credential section with the daemon's migration/recovery rules and
/// environment precedence. This temporary value is never persisted.
pub(crate) fn parse_for_credentials(contents: &str) -> anyhow::Result<Config> {
    let mut config = parse_for_section(contents, "http_request")?;
    zeroclaw_config::env_overrides::apply_env_overrides(&mut config)?;
    Ok(config)
}

/// The TOML parser error behind a [`parse_for_section`] or
/// `migrate_to_current` failure, for callers that report only where it is.
/// Its span is set only when the file is not valid TOML.
#[cfg(any(test, feature = "tools-external"))]
pub(crate) fn toml_error(error: &anyhow::Error) -> Option<&toml::de::Error> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<toml::de::Error>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_reads_use_effective_encryption_and_section_recovery() {
        const CHILD: &str = "CBT_CREDENTIAL_LOADER_TEST_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let enabled = mode == "true";
            let contents = format!(
                "schema_version = {CURRENT}\n[secrets]\nencrypt = {}\n[web_search]\nmax_results = \"ten\"\n[http_request.scoped_credentials]\nTEST = \"enc2:fixture\"\n",
                !enabled
            );
            let config = parse_for_credentials(&contents).unwrap();
            assert_eq!(config.secrets.encrypt, enabled);
            assert_eq!(
                config.http_request.scoped_credentials["TEST"],
                "enc2:fixture"
            );
            assert!(
                contents.contains(&format!("encrypt = {}", !enabled)),
                "reads never change persistence"
            );
            for broken in [
                "[http_request]\ntimeout_secs = \"bad\"\n",
                "[secrets]\nencrypt = \"bad\"\n",
                "[proxy]\nenabled = \"bad\"\n",
            ] {
                assert!(
                    parse_for_credentials(&format!("schema_version = {CURRENT}\n{broken}"))
                        .is_err(),
                    "required sections must fail closed"
                );
            }
            return;
        }
        for mode in ["true", "false"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "config_file::tests::credential_reads_use_effective_encryption_and_section_recovery", "--nocapture"])
                .env(CHILD, mode)
                .env("ZEROCLAW_secrets__encrypt", mode)
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    const CURRENT: u32 = zeroclaw_config::migration::CURRENT_SCHEMA_VERSION;

    /// Schema 2 holds channels in a layout the current `Config` does not
    /// deserialize; the daemon migrates it in memory and leaves it on disk.
    const SCHEMA_2_FILE: &str = r#"
schema_version = 2

[channels.discord]
enabled = true
bot_token = "tok"
guild_id = "123"

[web_search]
brave_api_key = "brave-from-disk"
"#;

    #[test]
    fn a_schema_2_file_loads_through_the_migration_chain() {
        assert!(
            toml::from_str::<Config>(SCHEMA_2_FILE).is_err(),
            "premise: a plain typed parse rejects this file"
        );
        let config = parse_for_section(SCHEMA_2_FILE, "web_search").unwrap();
        assert_eq!(
            config.web_search.brave_api_key.as_deref(),
            Some("brave-from-disk")
        );
    }

    #[test]
    fn a_broken_section_elsewhere_does_not_stop_the_read() {
        let contents = format!(
            "schema_version = {CURRENT}\n\n[gateway]\nport = \"8O80\"\n\n\
             [web_search]\nbrave_api_key = \"brave-from-disk\"\n"
        );
        assert!(migrate_to_current(&contents).is_err(), "premise");
        let config = parse_for_section(&contents, "web_search").unwrap();
        assert_eq!(
            config.web_search.brave_api_key.as_deref(),
            Some("brave-from-disk")
        );
    }

    /// The daemon would boot with `[web_search]` at its defaults, and a tool
    /// reading a key from it would see "not configured", or search
    /// anonymously. The broken section is reported instead.
    #[test]
    fn a_broken_copy_of_the_section_read_is_an_error() {
        let contents = format!(
            "schema_version = {CURRENT}\n\n[web_search]\n\
             brave_api_key = \"brave-from-disk\"\nmax_results = \"ten\"\n"
        );
        let error = parse_for_section(&contents, "web_search").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("config section `web_search` does not load"),
            "{message}"
        );
        assert!(toml_error(&error).and_then(toml::de::Error::span).is_none());

        // The same file still loads for a reader of another section.
        assert!(parse_for_section(&contents, "http_request").is_ok());
    }

    /// `[secrets]` decides how a stored key is decrypted and `[proxy]` which
    /// route an outbound request may take, so a reader of any section depends
    /// on both. A load that dropped either serves its default in its place;
    /// the read is refused, naming the section that does not load.
    #[test]
    fn a_broken_secrets_or_proxy_section_is_an_error_for_every_reader() {
        for (broken, dropped) in [
            ("[secrets]\nencrypt = \"typo\"\n", "secrets"),
            ("[proxy]\nenabled = \"typo\"\n", "proxy"),
        ] {
            let contents = format!(
                "schema_version = {CURRENT}\n\n{broken}\n[web_search]\n\
                 brave_api_key = \"brave-from-disk\"\n\n[http_request.secrets]\n\
                 api_token = \"fixture\"\n"
            );
            let load = migrate_to_current_salvaged(&contents);
            assert_eq!(load.dropped, vec![dropped.to_string()], "premise");
            assert_eq!(
                load.config.web_search.brave_api_key.as_deref(),
                Some("brave-from-disk"),
                "premise: the section read is intact"
            );

            for section in ["web_search", "http_request"] {
                let error = parse_for_section(&contents, section).unwrap_err();
                let message = format!("{error:#}");
                assert!(
                    message.contains(&format!("config section `{dropped}` does not load")),
                    "{section}: {message}"
                );
                assert!(message.contains(&format!("`{section}`")), "{message}");
            }
        }
    }

    /// A version the chain refuses leaves the salvaging loader nothing but
    /// defaults; that is not a usable read of any section.
    #[test]
    fn a_file_the_chain_refuses_is_an_error() {
        let contents = "schema_version = 99\n\n[web_search]\nbrave_api_key = \"k\"\n";
        let error = parse_for_section(contents, "web_search").unwrap_err();
        assert!(format!("{error:#}").contains("newer than this binary"));
    }

    /// Only the parser's location may leave this path when the file is not
    /// TOML: the salvaging loader logs the parser's message, which quotes
    /// the line, so it must not run at all.
    #[tokio::test]
    async fn a_file_that_is_not_toml_keeps_the_offending_line_out_of_the_log() {
        const SECRET: &str = "cf-live-3e1d9a7b-DISTINCTIVE-0c4f2a8e";
        const SENTINEL: &str = "config_file test: end of parse";

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // An unterminated string: the parser quotes this line in its message.
        let contents = format!("[web_search]\nbrave_api_key = \"{SECRET}\n");
        let error = parse_for_section(&contents, "web_search").unwrap_err();
        let span = toml_error(&error).and_then(toml::de::Error::span);
        assert!(span.is_some(), "the parser location is kept: {error:#}");

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            SENTINEL
        );
        let events = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut events = Vec::new();
            loop {
                let Ok(event) = rx.recv().await else {
                    continue;
                };
                let done = event.get("message").and_then(|m| m.as_str()) == Some(SENTINEL);
                events.push(event.to_string());
                if done {
                    return events;
                }
            }
        })
        .await
        .expect("the sentinel record arrives");
        for event in events {
            assert!(!event.contains(SECRET), "log record leaks: {event}");
        }
    }

    /// The production part of a source file: everything except top-level
    /// items gated by `#[cfg(test)]`. Relies on rustfmt layout, where such an
    /// item's body closes with a `}` alone at column 0.
    fn production_source(source: &str) -> String {
        let mut production = String::new();
        let mut lines = source.lines();
        while let Some(line) = lines.next() {
            if line != "#[cfg(test)]" {
                production.push_str(line);
                production.push('\n');
                continue;
            }
            for item_line in lines.by_ref() {
                let item_line = item_line.trim_end();
                if item_line.starts_with("#[") {
                    continue;
                }
                if item_line.ends_with('{') {
                    for body_line in lines.by_ref() {
                        if body_line == "}" {
                            break;
                        }
                    }
                    break;
                }
                if item_line.ends_with(';') || item_line.ends_with('}') {
                    break;
                }
            }
        }
        production
    }

    /// Typed parses of `config.toml` in `source`, as `(offset, excerpt)`.
    ///
    /// Whitespace is removed first, so formatting cannot hide a call, and
    /// whole-line `//` comments are dropped. Flagged: any `toml::from_str` /
    /// `toml::de::from_str` not turbofished to `toml::Value` or `toml::Table`
    /// (this also catches a type given by a `let` annotation or inferred),
    /// a `use toml::...` that imports `from_str` or `de`, and a `Config` built
    /// from a TOML value with `try_into::<..Config>` or `Config::deserialize`.
    fn typed_config_parses(source: &str) -> Vec<String> {
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::chars)
            .filter(|c| !c.is_whitespace())
            .collect();
        let excerpt = |at: usize| code[at..].chars().take(70).collect::<String>();
        let mut found = Vec::new();

        for call in ["toml::from_str", "toml::de::from_str"] {
            for (at, _) in code.match_indices(call) {
                let rest = &code[at + call.len()..];
                if !(rest.starts_with("::<toml::Value>") || rest.starts_with("::<toml::Table>")) {
                    found.push(excerpt(at));
                }
            }
        }
        for (at, _) in code.match_indices("usetoml::") {
            let statement = code[at..].split(';').next().unwrap_or_default();
            let imports_parser = statement
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|ident| ident == "from_str" || ident == "de");
            if imports_parser {
                found.push(excerpt(at));
            }
        }
        for (at, _) in code.match_indices("try_into::<") {
            let target = code[at..].split('>').next().unwrap_or_default();
            if target.ends_with("Config") {
                found.push(excerpt(at));
            }
        }
        for (at, _) in code.match_indices("Config::deserialize(") {
            found.push(excerpt(at));
        }
        found
    }

    /// Source files under `src/` whose production code may parse TOML into a
    /// typed value, each with why that value is not read from `config.toml`.
    /// The scan covers every other file; an entry here must still have such a
    /// parse, so a stale exception fails too.
    const TYPED_PARSE_EXCEPTIONS: &[(&str, &str)] = &[];

    /// Every `.rs` file under `dir`, as (path relative to `root` with `/`
    /// separators, contents).
    fn rust_sources(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut Vec<(String, String)>,
    ) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                rust_sources(root, &path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((relative, std::fs::read_to_string(&path).unwrap()));
            }
        }
    }

    /// Any tool can be given the config path, so the scan walks every source
    /// file of the crate rather than a list of known readers, which missed
    /// one before.
    #[test]
    fn no_tool_source_parses_config_toml_without_the_loader() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources = Vec::new();
        rust_sources(&root, &root, &mut sources);
        for reader in [
            "config_file.rs",
            "http_request.rs",
            "model_routing_config.rs",
            "proxy_config.rs",
            "web_search_tool.rs",
            "web_search_tool/autom.rs",
            "web_search_tool/sofya.rs",
        ] {
            assert!(
                sources.iter().any(|(file, _)| file == reader),
                "the walk reaches {reader}"
            );
        }

        let mut violations = Vec::new();
        for (file, source) in &sources {
            let found = typed_config_parses(&production_source(source));
            let exception = TYPED_PARSE_EXCEPTIONS
                .iter()
                .find(|(excepted, _)| excepted == file);
            match exception {
                Some((_, reason)) => assert!(
                    !found.is_empty(),
                    "{file} is excepted ({reason}) but has no typed parse left"
                ),
                None if !found.is_empty() => violations.push((file.clone(), found)),
                None => {}
            }
        }
        for (excepted, _) in TYPED_PARSE_EXCEPTIONS {
            assert!(
                sources.iter().any(|(file, _)| file == excepted),
                "excepted file {excepted} does not exist"
            );
        }
        assert!(
            violations.is_empty(),
            "typed parses of config.toml outside the loader (use \
             `config_file::parse_for_section`, or `migrate_to_current` before a \
             save, or add a named exception if the value is not config.toml): \
             {violations:#?}"
        );
    }

    #[test]
    fn the_scan_flags_each_shape_of_typed_parse() {
        for flagged in [
            "let c: Config = toml::from_str(&s)?;",
            "let c: zeroclaw_config::schema::Config =\n    toml::from_str(&s)?;",
            "let c = toml::from_str::<Config>(&s)?;",
            "let c = toml :: from_str :: < Config > (&s)?;",
            "let c: Config = toml::de::from_str(&s)?;",
            "use toml::from_str;\nlet c: Config = from_str(&s)?;",
            "use toml::{Value, de};",
            "let c = value.try_into::<zeroclaw_config::schema::Config>()?;",
            "let c = Config::deserialize(value)?;",
        ] {
            assert!(!typed_config_parses(flagged).is_empty(), "{flagged}");
        }
        for allowed in [
            "let v = toml::from_str::<toml::Value>(&s)?;",
            "let t = toml::from_str::<toml::Table>(&s)?;",
            "// a comment naming toml::from_str::<Config>(&s)",
            "let c = migrate_to_current(&s)?;",
        ] {
            assert!(typed_config_parses(allowed).is_empty(), "{allowed}");
        }
    }

    #[test]
    fn the_scan_skips_test_items_only() {
        let source = "fn a() {}\n\n#[cfg(test)]\nmod tests {\n    fn b() {\n        \
                      toml::from_str::<Config>(s);\n    }\n}\n\nfn c() {\n    \
                      toml::from_str::<Config>(s);\n}\n";
        let production = production_source(source);
        assert!(production.contains("fn a()") && production.contains("fn c()"));
        assert!(!production.contains("fn b()"));
        assert_eq!(typed_config_parses(&production).len(), 1);
    }
}

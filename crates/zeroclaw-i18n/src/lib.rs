//! Fluent-based i18n for tool descriptions.
//!
//! English descriptions are embedded via `include_str!` at compile time.
//! Non-English locales are loaded from disk and override English per-key.

mod generated_locales;

use fluent::{FluentArgs, FluentBundle, FluentResource};
use std::collections::HashMap;
use std::sync::OnceLock;

static DESCRIPTIONS: OnceLock<HashMap<String, String>> = OnceLock::new();
static CLI_STRINGS: OnceLock<HashMap<String, String>> = OnceLock::new();
static CLI_FTL_SOURCES: OnceLock<CliFtlSources> = OnceLock::new();
static LOCALE: OnceLock<String> = OnceLock::new();

/// The canonical locale registry. Repo-root `locales.toml` remains the single
/// place a locale is added; `cargo generate installers runtime-locales` renders
/// it into `generated_locales.rs` inside this crate, and CI fails on drift.
///
/// This used to be `include_str!("../../../locales.toml")`. That reaches outside
/// the crate directory, and `cargo package` copies only the package directory,
/// so the read made this crate unpublishable.
static AVAILABLE_LOCALES: OnceLock<Vec<LocaleOption>> = OnceLock::new();

/// One selectable locale: its `code` (e.g. `ja`) and display `label`
/// (e.g. `日本語`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleOption {
    pub code: String,
    pub label: String,
}

/// Locales the build knows about, from the embedded `locales.toml`. Cheap:
/// parsed once, then returns a borrow of the cached `'static` vector.
pub fn available_locales() -> &'static [LocaleOption] {
    AVAILABLE_LOCALES
        .get_or_init(|| {
            crate::generated_locales::AVAILABLE_LOCALES
                .iter()
                .map(|o| LocaleOption {
                    code: o.code.to_string(),
                    label: o.label.to_string(),
                })
                .collect()
        })
        .as_slice()
}

struct CliFtlSources {
    locale: String,
    disk: Option<String>,
    builtin: Option<&'static str>,
}

/// Initialize with a specific locale. No-op after first call.
pub fn init(locale: &str) {
    let locale = LOCALE.get_or_init(|| normalize_locale(locale));
    DESCRIPTIONS.get_or_init(|| load_descriptions(locale));
    CLI_STRINGS.get_or_init(|| load_cli_strings(locale));
    CLI_FTL_SOURCES.get_or_init(|| load_cli_ftl_sources(locale));
}

/// Get a tool catalog string by key (e.g. "tool-cron-add-param-delivery").
pub fn get_tool_string(key: &str) -> Option<&'static str> {
    let map = DESCRIPTIONS.get_or_init(|| load_descriptions(active_locale()));
    map.get(key).map(String::as_str)
}

/// Get a required tool catalog string by key, reporting missing Fluent strings centrally.
pub fn get_required_tool_string(key: &str) -> String {
    get_tool_string(key)
        .map(str::to_string)
        .unwrap_or_else(|| missing_tool_string(key))
}

/// Get a tool description by tool name (e.g. "shell", "file_read").
pub fn get_tool_description(tool_name: &str) -> Option<&'static str> {
    let key = format!("tool-{}", tool_name.replace('_', "-"));
    get_tool_string(&key)
}

/// Get a CLI string by key (e.g. "cli-config-about").
pub fn get_cli_string(key: &str) -> Option<String> {
    let map = CLI_STRINGS.get_or_init(|| load_cli_strings(active_locale()));
    map.get(key).cloned()
}

/// Get a CLI string by key and format it with Fluent external arguments.
pub fn get_cli_string_with_args(key: &str, args: &[(&str, &str)]) -> Option<String> {
    format_cli_string_with_args(cli_ftl_sources(), key, args)
}

/// Get a required CLI string by key, reporting missing Fluent strings centrally.
pub fn get_required_cli_string(key: &str) -> String {
    get_cli_string(key).unwrap_or_else(|| missing_cli_string(key))
}

/// Get a required CLI string by key and format it with Fluent external arguments.
pub fn get_required_cli_string_with_args(key: &str, args: &[(&str, &str)]) -> String {
    get_cli_string_with_args(key, args).unwrap_or_else(|| missing_cli_string(key))
}

fn active_locale() -> &'static str {
    LOCALE.get_or_init(detect_locale).as_str()
}

fn cli_ftl_sources() -> &'static CliFtlSources {
    CLI_FTL_SOURCES.get_or_init(|| load_cli_ftl_sources(active_locale()))
}

#[doc(hidden)]
pub fn get_english_cli_string_with_args(key: &str, args: &[(&str, &str)]) -> String {
    let english = CliFtlSources {
        locale: "en".to_string(),
        disk: None,
        builtin: None,
    };
    format_cli_string_with_args(&english, key, args).unwrap_or_else(|| missing_cli_string(key))
}

/// Render a key from a caller-supplied disk override without changing the
/// process-global locale. This keeps locale-sensitive boundary tests isolated.
#[doc(hidden)]
pub fn get_disk_override_cli_string_for_test(
    locale: &str,
    disk_ftl: &str,
    key: &str,
    args: &[(&str, &str)],
) -> String {
    let sources = CliFtlSources {
        locale: locale.to_string(),
        disk: Some(disk_ftl.to_string()),
        builtin: builtin_cli_ftl_source(locale),
    };
    format_cli_string_with_args(&sources, key, args).unwrap_or_else(|| missing_cli_string(key))
}

fn missing_cli_string(key: &str) -> String {
    zeroclaw_log::record!(
        WARN,
        zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(serde_json::json!({"error_key": "i18n.missing_cli_string", "key": key})),
        "missing CLI Fluent string"
    );
    format!("{{{key}}}")
}

fn missing_tool_string(key: &str) -> String {
    zeroclaw_log::record!(
        WARN,
        zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(serde_json::json!({"error_key": "i18n.missing_tool_string", "key": key})),
        "missing tool Fluent string"
    );
    format!("{{{key}}}")
}

fn load_descriptions(locale: &str) -> HashMap<String, String> {
    let mut map = format_ftl_messages(include_str!("../locales/en/tools.ftl"), "en");
    if locale != "en"
        && let Some(locale_ftl) = load_ftl_from_disk(locale, "tools.ftl")
    {
        map.extend(format_ftl_messages(&locale_ftl, locale));
    }
    map
}

fn load_cli_strings(locale: &str) -> HashMap<String, String> {
    let disk = (locale != "en")
        .then(|| load_ftl_from_disk(locale, "cli.ftl"))
        .flatten();
    load_cli_strings_from_sources(locale, builtin_cli_ftl_source(locale), disk.as_deref())
}

fn load_cli_strings_from_sources(
    locale: &str,
    builtin: Option<&str>,
    disk: Option<&str>,
) -> HashMap<String, String> {
    let mut map = format_ftl_messages(include_str!("../locales/en/cli.ftl"), "en");
    if locale != "en" {
        if let Some(locale_ftl) = builtin {
            map.extend(format_ftl_messages(locale_ftl, locale));
        }
        if let Some(locale_ftl) = disk {
            map.extend(format_ftl_messages(locale_ftl, locale));
        }
    }
    map
}

fn load_cli_ftl_sources(locale: &str) -> CliFtlSources {
    CliFtlSources {
        locale: locale.to_string(),
        disk: (locale != "en")
            .then(|| load_ftl_from_disk(locale, "cli.ftl"))
            .flatten(),
        builtin: (locale != "en")
            .then(|| builtin_cli_ftl_source(locale))
            .flatten(),
    }
}

fn builtin_cli_ftl_source(locale: &str) -> Option<&'static str> {
    match locale {
        "es" => Some(include_str!("../locales/es/cli.ftl")),
        "fr" => Some(include_str!("../locales/fr/cli.ftl")),
        "ja" => Some(include_str!("../locales/ja/cli.ftl")),
        "zh-CN" => Some(include_str!("../locales/zh-CN/cli.ftl")),
        _ => None,
    }
}

fn format_cli_string_with_args(
    sources: &CliFtlSources,
    key: &str,
    args: &[(&str, &str)],
) -> Option<String> {
    if let Some(locale_ftl) = sources.disk.as_deref()
        && let Some(value) = format_ftl_message(locale_ftl, &sources.locale, key, args)
    {
        return Some(value);
    }
    if let Some(locale_ftl) = sources.builtin
        && let Some(value) = format_ftl_message(locale_ftl, &sources.locale, key, args)
    {
        return Some(value);
    }
    format_ftl_message(include_str!("../locales/en/cli.ftl"), "en", key, args)
}

fn format_ftl_messages(ftl_source: &str, locale: &str) -> HashMap<String, String> {
    let resource =
        FluentResource::try_new(ftl_source.to_string()).unwrap_or_else(|(resource, _)| resource);
    let language_identifier = match locale.parse() {
        Ok(identifier) => identifier,
        Err(_) => "en"
            .parse()
            .expect("static English Fluent locale must parse"),
    };
    let mut bundle = FluentBundle::new(vec![language_identifier]);
    bundle.set_use_isolating(false);
    let _ = bundle.add_resource(resource);

    let mut map = HashMap::new();
    for line in ftl_source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }
        if let Some(identifier) = trimmed.split(" =").next()
            && let Some(message) = bundle.get_message(identifier)
            && let Some(pattern) = message.value()
        {
            let mut errors = vec![];
            let value = bundle.format_pattern(pattern, None, &mut errors);
            if errors.is_empty() {
                map.insert(identifier.to_string(), value.into_owned());
            }
        }
    }
    map
}

fn format_ftl_message(
    ftl_source: &str,
    locale: &str,
    key: &str,
    args: &[(&str, &str)],
) -> Option<String> {
    let resource =
        FluentResource::try_new(ftl_source.to_string()).unwrap_or_else(|(resource, _)| resource);
    let language_identifier = match locale.parse() {
        Ok(identifier) => identifier,
        Err(_) => "en"
            .parse()
            .expect("static English Fluent locale must parse"),
    };
    let mut bundle = FluentBundle::new(vec![language_identifier]);
    bundle.set_use_isolating(false);
    let _ = bundle.add_resource(resource);

    let message = bundle.get_message(key)?;
    let pattern = message.value()?;
    let mut fluent_args = FluentArgs::new();
    for (name, value) in args {
        fluent_args.set(*name, *value);
    }
    let mut errors = vec![];
    let value = bundle.format_pattern(pattern, Some(&fluent_args), &mut errors);
    if errors.is_empty() {
        Some(value.into_owned())
    } else {
        None
    }
}

fn load_ftl_from_disk(locale: &str, filename: &str) -> Option<String> {
    load_ftl_with_reader(locale, filename, |p| std::fs::read_to_string(p).ok())
}

/// Path-resolution + read wiring for locale FTL, with an injectable reader so
/// tests can verify which path is consulted without touching the real
/// filesystem. Production passes `std::fs::read_to_string`.
fn load_ftl_with_reader(
    locale: &str,
    filename: &str,
    read: impl Fn(&std::path::Path) -> Option<String>,
) -> Option<String> {
    let path = zeroclaw_config::schema::ftl_locale_dir(locale)
        .ok()
        .map(|d| d.join(filename));
    let search_paths = [path];
    for path in search_paths.into_iter().flatten() {
        if let Some(content) = read(&path) {
            zeroclaw_log::record!(
                DEBUG,
                zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(serde_json::json!({"path": path.display().to_string()})),
                "loaded locale FTL from disk"
            );
            return Some(content);
        }
    }
    None
}

/// Detect locale: config.toml → system locale (via `sys-locale`) → "en".
pub fn detect_locale() -> String {
    locale_from_config()
        .or_else(locale_from_system)
        .unwrap_or_else(|| "en".to_string())
}

/// Auto-detect locale from the OS when config sets none. `sys-locale` is
/// cross-platform: on Unix it checks `LANGUAGE` > `LC_ALL` > `LC_MESSAGES` >
/// `LANG`, and on Windows/macOS it queries the OS directly.
fn locale_from_system() -> Option<String> {
    pick_locale(sys_locale::get_locales())
}

fn pick_locale(mut candidates: impl Iterator<Item = String>) -> Option<String> {
    candidates.find_map(|raw| normalized_env_locale(&raw))
}

/// Pure: normalize a raw OS locale value, rejecting the POSIX
/// "no locale configured" sentinels ("", "C", "POSIX"). Split out from
/// `locale_from_system` so it is testable without environment access —
/// no test may touch real env vars to verify locale logic.
fn normalized_env_locale(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("c")
        || trimmed.eq_ignore_ascii_case("posix")
    {
        return None;
    }
    Some(normalize_locale(trimmed))
}

fn read_config_table() -> Option<toml::Table> {
    if let Ok(custom) = std::env::var("ZEROCLAW_CONFIG_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let path = std::path::PathBuf::from(trimmed).join("config.toml");
            return std::fs::read_to_string(&path)
                .ok()
                .and_then(|c| c.parse().ok());
        }
    }

    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(base) = directories::BaseDirs::new() {
        candidates.push(base.home_dir().join(".zeroclaw/config.toml"));
        candidates.push(base.config_dir().join("zeroclaw/config.toml"));
    }
    for path in &candidates {
        if let Ok(contents) = std::fs::read_to_string(path) {
            return contents.parse().ok();
        }
    }
    None
}

fn locale_from_config() -> Option<String> {
    locale_from_table(read_config_table())
}

/// Pure: extract a normalized locale from an already-parsed config table.
/// Split out from `locale_from_config` so it is testable without filesystem or
/// environment access — no test may touch the real FS to verify locale logic.
fn locale_from_table(table: Option<toml::Table>) -> Option<String> {
    let table = table?;
    let locale = table.get("locale")?.as_str()?.trim().to_string();
    if locale.is_empty() {
        return None;
    }
    Some(normalize_locale(&locale))
}

/// Normalize "zh_CN.UTF-8" → "zh-CN". A regional tag the registry has no
/// catalogue for falls back to its language ("fr_FR.UTF-8" → "fr"), as an OS
/// usually reports the region and the catalogues are per language.
pub fn normalize_locale(raw: &str) -> String {
    let tag = raw
        .split(['.', '@'])
        .next()
        .unwrap_or(raw)
        .replace('_', "-");
    let known = |code: &str| {
        available_locales()
            .iter()
            .find(|l| l.code.eq_ignore_ascii_case(code))
            .map(|l| l.code.clone())
    };
    known(&tag)
        .or_else(|| tag.split('-').next().and_then(known))
        .unwrap_or(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_deadline_falls_back_safely_with_legacy_translation_overrides() {
        let key = "channel-runtime-task-deadline";
        for locale in ["es", "fr", "ja", "zh-CN"] {
            let sources = CliFtlSources {
                locale: locale.to_string(),
                builtin: Some("channel-runtime-request-timeout = Legacy built-in retry suggestion"),
                disk: Some("channel-runtime-request-timeout = Legacy retry suggestion".to_string()),
            };
            let message = format_cli_string_with_args(&sources, key, &[]).unwrap();
            assert_eq!(
                message,
                "⚠️ The task reached its processing deadline. Some actions may have completed; verify their state before retrying."
            );
        }
    }

    #[test]
    fn english_descriptions_are_embedded() {
        let map = format_ftl_messages(include_str!("../locales/en/tools.ftl"), "en");
        assert!(map.contains_key("tool-shell"));
        assert!(map.contains_key("tool-file-read"));
        assert!(!map.contains_key("tool-nonexistent"));
    }

    #[test]
    fn cron_delivery_guidance_preserves_machine_fields_in_every_locale() {
        let catalogs = [
            ("en", include_str!("../locales/en/tools.ftl")),
            ("es", include_str!("../locales/es/tools.ftl")),
            ("fr", include_str!("../locales/fr/tools.ftl")),
            ("ja", include_str!("../locales/ja/tools.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/tools.ftl")),
        ];
        for (locale, source) in catalogs {
            let map = format_ftl_messages(source, locale);
            for (key, machine_field) in [
                ("tool-cron-add", "delivery_configured=true"),
                ("tool-cron-add-param-delivery", "'none'"),
                ("tool-cron-list", "delivery_configured=false"),
                ("tool-cron-run", "output_delivered"),
            ] {
                let description = map.get(key).map(String::as_str).unwrap_or_default();
                assert!(
                    description.contains(machine_field),
                    "{locale} {key} must preserve {machine_field}: {description}"
                );
            }
        }

        let english = format_ftl_messages(include_str!("../locales/en/tools.ftl"), "en");
        assert!(
            english["tool-cron-add"]
                .contains("only in supported channel turns with a reply target"),
            "cron_add must preserve the supported-channel delivery default"
        );
        assert!(
            english["tool-cron-add"].contains("no channel delivery is attempted"),
            "cron_add must say what mode 'none' does"
        );
        assert!(
            english["tool-cron-run"].contains("not proof of delivery"),
            "cron_run must separate execution output from delivery"
        );
        assert!(
            english["tool-cron-add"].contains("after_seconds")
                && english["tool-cron-add"].contains("delivery.thread_id"),
            "cron_add catalog text must preserve the native scheduling and threading guidance"
        );
        assert!(
            english["tool-cron-add"].contains("schedule={\"kind\":\"after\"")
                && english["tool-cron-add"].contains("delivery={\"mode\":\"announce\""),
            "cron_add catalog examples must render literal JSON braces"
        );
    }

    #[test]
    fn unknown_locale_falls_back_to_english() {
        let map = load_descriptions("xx-FAKE");
        assert!(map.contains_key("tool-shell"));
    }

    #[test]
    fn cli_string_formats_external_args() {
        let value = format_ftl_message(
            "cli-test = Value { $value }",
            "en",
            "cli-test",
            &[("value", "42")],
        );
        assert_eq!(value.as_deref(), Some("Value 42"));
    }

    #[test]
    fn executable_degraded_guidance_falls_back_past_stale_translated_catalog() {
        let stale_disk =
            "cli-config-section-degraded = advertencia: Ejecuta `zeroclaw config migrate`.\n";
        let executable = "/opt/zeroclaw/bin/zeroclaw";

        let rendered = get_disk_override_cli_string_for_test(
            "es",
            stale_disk,
            "cli-config-section-degraded-executable",
            &[
                ("section", "risk_profiles"),
                ("path", "/tmp/config.toml"),
                ("executable", executable),
            ],
        );

        assert!(rendered.contains(executable));
        assert!(rendered.contains("config migrate"));
        assert!(!rendered.contains("`zeroclaw config migrate`"));
    }

    #[test]
    fn codex_refresh_reimport_hint_preserves_the_command_in_every_locale() {
        let command =
            "zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json";
        for locale in available_locales() {
            let source = match locale.code.as_str() {
                "en" => include_str!("../locales/en/cli.ftl"),
                code => builtin_cli_ftl_source(code).expect("built-in CLI messages"),
            };
            let hint = format_ftl_message(
                source,
                &locale.code,
                "cli-auth-codex-refresh-reused",
                &[("command", command)],
            )
            .expect("reimport hint must exist in the selected locale");
            assert!(hint.contains(command), "{}", locale.code);
            assert!(hint.contains("--profile <name>"), "{}", locale.code);
        }
    }

    #[test]
    fn paircode_cli_strings_format_in_every_builtin_locale() {
        let endpoint = "gateway.example:49001";
        let cases = [
            ("cli-pairing-fetch-failed", &[("endpoint", endpoint)][..]),
            ("cli-pairing-no-code", &[][..]),
            ("cli-pairing-requests-accepted", &[][..]),
            ("cli-pairing-enable-config", &[][..]),
            ("cli-pairing-show-only", &[][..]),
            ("cli-pairing-pair-another", &[][..]),
            ("cli-pairing-revoke-replace", &[][..]),
            ("cli-pairing-new-code-unavailable", &[][..]),
            ("cli-pairing-retry-or-rotate", &[][..]),
            ("cli-pairing-rotate-no-code", &[][..]),
            ("cli-pairing-check-enabled", &[][..]),
            ("cli-pairing-inspect", &[][..]),
        ];
        let locales = [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ];

        for (source, locale) in locales {
            for (key, args) in cases {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                assert!(!value.trim().is_empty(), "{key} is empty in {locale}");
            }
        }

        assert_eq!(
            format_ftl_message(
                include_str!("../locales/en/cli.ftl"),
                "en",
                "cli-pairing-fetch-failed",
                &[("endpoint", endpoint)],
            )
            .as_deref(),
            Some("❌ Failed to fetch pairing code from gateway at gateway.example:49001")
        );
        let spanish_fetch = format_ftl_message(
            include_str!("../locales/es/cli.ftl"),
            "es",
            "cli-pairing-fetch-failed",
            &[("endpoint", endpoint)],
        )
        .expect("Spanish paircode fetch failure should format");
        assert!(spanish_fetch.contains(endpoint));
    }

    #[test]
    fn lifecycle_progress_strings_exist_in_every_builtin_locale() {
        let keys = [
            "channel-runtime-progress-received",
            "channel-runtime-progress-planning",
            "channel-runtime-progress-waiting-on-model",
            "channel-runtime-progress-running-tool",
            "channel-runtime-progress-compacting-context",
            "channel-runtime-progress-finalizing-response",
        ];
        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for key in keys {
                let value = format_ftl_message(source, locale, key, &[])
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                assert!(!value.trim().is_empty(), "{key} is empty in {locale}");
            }
        }
    }

    #[test]
    fn cron_runs_strings_format_in_every_builtin_locale() {
        // The header interpolates the shown count, so it must format with
        // the same argument the CLI passes; the none message takes none.
        let keys: [(&str, &[(&str, &str)]); 2] = [
            ("cli-cron-runs-header", &[("count", "2")][..]),
            ("cli-cron-runs-none", &[][..]),
        ];
        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for (key, args) in keys {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                assert!(!value.trim().is_empty(), "{key} is empty in {locale}");
            }
        }
    }

    #[test]
    fn status_cli_strings_format_dynamic_entries() {
        let keys = [
            (
                "cli-status-agent-risk-profile",
                &[("alias", "ops"), ("level", "High")][..],
                ["ops=High"].as_slice(),
            ),
            (
                "cli-status-agent-no-risk-profile-summary",
                &[("alias", "ops")][..],
                ["ops", "risk_profile"].as_slice(),
            ),
            (
                "cli-status-web-ui-found",
                &[("path", "/srv/zeroclaw/web/dist")][..],
                ["Web UI", "/srv/zeroclaw/web/dist"].as_slice(),
            ),
            ("cli-status-web-ui-missing", &[][..], ["Web UI"].as_slice()),
            (
                "cli-status-channel-configured",
                &[("status", "configured")][..],
                ["✅ configured"].as_slice(),
            ),
            (
                "cli-status-channel-not-configured",
                &[("status", "not configured")][..],
                ["❌ not configured"].as_slice(),
            ),
        ];

        for locale in available_locales() {
            let sources = load_cli_ftl_sources(locale.code.as_str());
            for (key, args, expected_parts) in keys {
                let value = format_cli_string_with_args(&sources, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {}", locale.code));
                for expected_part in expected_parts {
                    assert!(
                        value.contains(expected_part),
                        "{} in {} should contain {expected_part:?}, got {value:?}",
                        key,
                        locale.code
                    );
                }
                assert!(
                    !value.contains('{'),
                    "{} in {} should not leak a missing Fluent placeholder: {value:?}",
                    key,
                    locale.code
                );
            }
        }
    }

    #[test]
    fn zh_cn_wechat_translations_preserve_machine_facing_tokens() {
        let zh_cn = include_str!("../locales/zh-CN/cli.ftl");
        let bind = format_ftl_message(
            zh_cn,
            "zh-CN",
            "cli-wechat-send-bind-command",
            &[("command", "/bind")],
        )
        .expect("zh-CN bind command should format");
        assert!(bind.contains("WeChat"));
        assert!(bind.contains("/bind"));
        assert!(bind.contains("<code>"));

        let success = format_ftl_message(zh_cn, "zh-CN", "cli-wechat-bound-success", &[])
            .expect("zh-CN bind success should format");
        assert!(success.contains("WeChat"));
        assert!(success.contains("ZeroClaw"));
    }

    #[test]
    fn zh_cn_cli_strings_load_from_builtin_source() {
        let map = load_cli_strings("zh-CN");
        assert_eq!(
            map.get("cli-wechat-connected").map(String::as_str),
            Some("✅ WeChat 已连接！")
        );

        let sources = load_cli_ftl_sources("zh-CN");
        let value = format_cli_string_with_args(
            &sources,
            "cli-wechat-pairing-required",
            &[("code", "123456")],
        )
        .expect("zh-CN built-in CLI source should format args");
        assert!(value.contains("WeChat"));
        assert!(value.contains("123456"));
        assert!(value.contains("需要绑定"));
    }

    #[test]
    fn argumented_cli_strings_fall_back_from_disk_to_builtin_locale() {
        let sources = CliFtlSources {
            locale: "zh-CN".to_string(),
            disk: Some("cli-wechat-connected = stale workspace override".to_string()),
            builtin: builtin_cli_ftl_source("zh-CN"),
        };

        let overridden = format_cli_string_with_args(&sources, "cli-wechat-connected", &[])
            .expect("disk override should still win when present");
        assert_eq!(overridden, "stale workspace override");

        let built_in = format_cli_string_with_args(
            &sources,
            "cli-wechat-pairing-required",
            &[("code", "123456")],
        )
        .expect("missing disk key should fall back to built-in zh-CN");
        assert!(built_in.contains("123456"));
        assert!(built_in.contains("需要绑定"));
    }

    #[test]
    fn quickstart_terminal_size_errors_format_from_english_fluent() {
        let width_message = get_english_cli_string_with_args(
            "cli-quickstart-terminal-too-narrow",
            &[("min_width", "3"), ("width", "2")],
        );
        assert_eq!(
            width_message,
            "Quickstart needs a terminal at least 3 columns wide; the current terminal is 2 columns. Widen the terminal and try again."
        );

        let height_message = get_english_cli_string_with_args(
            "cli-quickstart-terminal-too-short",
            &[("height", "8"), ("min_height", "9")],
        );
        assert_eq!(
            height_message,
            "Quickstart needs a terminal at least 9 rows tall; the current terminal is 8 rows. Make the terminal taller and try again."
        );

        let resized_message = get_english_cli_string_with_args(
            "cli-quickstart-terminal-resized",
            &[
                ("initial_width", "40"),
                ("initial_height", "9"),
                ("current_width", "4"),
                ("current_height", "9"),
            ],
        );
        assert_eq!(
            resized_message,
            "The terminal changed from 40x9 to 4x9 while the Quickstart checklist was open. Reopen the checklist to continue."
        );

        assert_eq!(
            get_english_cli_string_with_args("cli-quickstart-empty-checklist", &[]),
            "Quickstart cannot open an empty checklist."
        );
    }

    #[test]
    fn quickstart_terminal_geometry_errors_are_defined_in_every_locale() {
        // The checklist fails closed when `Term::size_checked()` returns None.
        // That path is only reachable through this key, so a locale missing it
        // would render the raw `{key}` placeholder to the user at exactly the
        // moment we are refusing to draw an unverifiable menu.
        let cases = [
            ("cli-quickstart-terminal-size-unknown", vec![]),
            (
                "cli-quickstart-terminal-too-narrow",
                vec![("min_width", "20"), ("width", "19")],
            ),
            (
                "cli-quickstart-terminal-too-short",
                vec![("min_height", "9"), ("height", "8")],
            ),
            (
                "cli-quickstart-terminal-resized",
                vec![
                    ("initial_width", "80"),
                    ("initial_height", "20"),
                    ("current_width", "40"),
                    ("current_height", "20"),
                ],
            ),
            ("cli-quickstart-empty-checklist", vec![]),
        ];
        for locale in available_locales() {
            let source = if locale.code == "en" {
                include_str!("../locales/en/cli.ftl")
            } else {
                builtin_cli_ftl_source(&locale.code)
                    .unwrap_or_else(|| panic!("{} must have a built-in CLI catalogue", locale.code))
            };
            for (key, args) in &cases {
                let message = format_ftl_message(source, &locale.code, key, args)
                    .unwrap_or_else(|| panic!("{}: {key} should be defined", locale.code));
                assert!(
                    !message.trim().is_empty(),
                    "{}: {key} should not be empty",
                    locale.code
                );
                assert!(
                    !message.contains('{'),
                    "{}: {key} should interpolate every argument; got {message:?}",
                    locale.code
                );
            }
        }

        assert_eq!(
            get_english_cli_string_with_args("cli-quickstart-terminal-size-unknown", &[]),
            "Quickstart could not determine the terminal size, so it cannot verify the checklist fits. Run it from a terminal that reports its dimensions, or use `zeroclaw config set <path> <value>` for headless configuration."
        );
    }

    #[test]
    fn telegram_command_menu_descriptions_are_translated_per_locale() {
        // Pin the exact English wording as an independent oracle: the
        // telegram.rs tests now resolve their expectations through this same
        // catalog, so they can no longer catch an accidental change to the
        // English text. This literal comparison can.
        let keys = [
            (
                "channel-telegram-cmd-new-desc",
                "Start a new conversation session",
            ),
            (
                "channel-telegram-cmd-clear-desc",
                "Clear this conversation session",
            ),
            (
                "channel-telegram-cmd-stop-desc",
                "Cancel the current in-flight task",
            ),
            (
                "channel-telegram-cmd-model-desc",
                "Show or switch the current model",
            ),
            (
                "channel-telegram-cmd-models-desc",
                "List available model_providers or switch model_provider",
            ),
            (
                "channel-telegram-cmd-config-desc",
                "Show current configuration",
            ),
        ];

        // These descriptions are sent to Telegram's setMyCommands, which rejects
        // the whole request if any description exceeds its length limit. The
        // channel layer truncates skill/tool descriptions at a conservative cap;
        // the built-in menu descriptions bypass that truncation, so guard their
        // length (across every locale) here instead — an over-long translation
        // then fails this test rather than breaking command registration at
        // runtime. Keep in sync with TELEGRAM_COMMAND_DESCRIPTION_MAX_LEN.
        const MAX_DESC_CHARS: usize = 100;

        // Read the checked-in sources directly. The runtime loader deliberately
        // overlays per-user disk catalogs, but those overrides must not be able
        // to mask a missing or stale translation in the committed catalog.
        let en_map = format_ftl_messages(include_str!("../locales/en/cli.ftl"), "en");
        let locale_maps = [
            (
                "es",
                format_ftl_messages(include_str!("../locales/es/cli.ftl"), "es"),
            ),
            (
                "fr",
                format_ftl_messages(include_str!("../locales/fr/cli.ftl"), "fr"),
            ),
            (
                "ja",
                format_ftl_messages(include_str!("../locales/ja/cli.ftl"), "ja"),
            ),
            (
                "zh-CN",
                format_ftl_messages(include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ),
        ];
        for (key, expected_en) in keys {
            let en_value = en_map
                .get(key)
                .unwrap_or_else(|| panic!("missing en value for {key}"));
            assert!(
                !en_value.is_empty(),
                "en value for {key} should not be empty"
            );
            assert!(
                !en_value.starts_with('{'),
                "en value for {key} resolved to the missing-key sentinel: {en_value}"
            );
            assert_eq!(
                en_value, expected_en,
                "en value for {key} should match the pinned English wording"
            );
            assert!(
                en_value.chars().count() <= MAX_DESC_CHARS,
                "en value for {key} is {} chars, over the {MAX_DESC_CHARS}-char Telegram menu cap: {en_value}",
                en_value.chars().count()
            );

            for (locale, map) in &locale_maps {
                let value = map
                    .get(key)
                    .unwrap_or_else(|| panic!("missing {locale} value for {key}"));
                assert!(
                    !value.is_empty(),
                    "{locale} value for {key} should not be empty"
                );
                assert!(
                    !value.starts_with('{'),
                    "{locale} value for {key} resolved to the missing-key sentinel: {value}"
                );
                assert_ne!(
                    value, en_value,
                    "{locale} value for {key} should be translated, not just the English fallback"
                );
                assert!(
                    value.chars().count() <= MAX_DESC_CHARS,
                    "{locale} value for {key} is {} chars, over the {MAX_DESC_CHARS}-char Telegram menu cap: {value}",
                    value.chars().count()
                );
            }
        }
    }

    #[test]
    fn telegram_command_description_falls_back_to_english_when_locale_key_is_missing() {
        // Exercise the same no-argument map-loading path used by
        // `get_required_cli_string`, with a valid built-in locale catalog that
        // intentionally omits the key under test.
        let map = load_cli_strings_from_sources(
            "fr",
            Some("channel-telegram-cmd-clear-desc = Effacer cette session de conversation"),
            None,
        );
        let rendered = map
            .get("channel-telegram-cmd-new-desc")
            .expect("missing French command description should fall back to English");

        assert_eq!(rendered, "Start a new conversation session");
    }

    #[test]
    fn disk_approval_override_cannot_rewrite_parser_commands() {
        let sources = CliFtlSources {
            locale: "es".to_string(),
            disk: Some(
                "channel-approval-reply-instruction-yesno = Traducido: { $always_command }, { $yes_command }, { $no_command }"
                    .to_string(),
            ),
            builtin: builtin_cli_ftl_source("es"),
        };
        let token = "abc123";
        let yes_command = format!("{token} yes");
        let no_command = format!("{token} no");
        let always_command = format!("{token} always");

        let rendered = format_cli_string_with_args(
            &sources,
            "channel-approval-reply-instruction-yesno",
            &[
                ("yes_command", yes_command.as_str()),
                ("no_command", no_command.as_str()),
                ("always_command", always_command.as_str()),
            ],
        )
        .expect("disk override should format");

        assert_eq!(rendered, "Traducido: abc123 always, abc123 yes, abc123 no");
    }

    #[test]
    fn wechat_cli_strings_format_from_fluent() {
        let keys = [
            (
                "cli-wechat-pairing-required",
                &[("code", "123456")][..],
                ["123456"].as_slice(),
            ),
            (
                "cli-wechat-send-bind-command",
                &[("command", "/bind")][..],
                ["WeChat", "/bind", "<code>"].as_slice(),
            ),
            (
                "cli-wechat-qr-login",
                &[("attempt", "1"), ("max", "3")][..],
                ["1", "3"].as_slice(),
            ),
            ("cli-wechat-scan-to-connect", &[][..], ["WeChat"].as_slice()),
            (
                "cli-wechat-qr-url",
                &[("url", "https://example.test/qr")][..],
                ["https://example.test/qr"].as_slice(),
            ),
            (
                "cli-wechat-qr-expired-giving-up",
                &[("max", "3")][..],
                ["3"].as_slice(),
            ),
            ("cli-wechat-qr-fetch-failed", &[][..], ["WeChat"].as_slice()),
            (
                "cli-wechat-qr-fetch-status-failed",
                &[("status", "500"), ("body", "server error")][..],
                ["WeChat", "500", "server error"].as_slice(),
            ),
            (
                "cli-wechat-missing-response-field",
                &[("field", "qrcode")][..],
                ["WeChat", "qrcode"].as_slice(),
            ),
            ("cli-wechat-scanned-confirm", &[][..], [].as_slice()),
            ("cli-wechat-qr-expired-refreshing", &[][..], [].as_slice()),
            (
                "cli-wechat-login-confirmed-missing-field",
                &[("field", "bot_token")][..],
                ["bot_token"].as_slice(),
            ),
            ("cli-wechat-connected", &[][..], ["WeChat"].as_slice()),
            (
                "cli-wechat-bound-success",
                &[][..],
                ["WeChat", "ZeroClaw"].as_slice(),
            ),
            ("cli-wechat-invalid-bind-code", &[][..], [].as_slice()),
        ];
        for source in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for (key, args, expected_parts) in keys {
                let value = format_ftl_message(source.0, source.1, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {}", source.1));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {} should preserve {expected}",
                        source.1
                    );
                }
            }
        }
    }

    #[test]
    fn doctor_ctxwin_write_failed_formats_in_english_and_japanese() {
        let cases = [(
            "cli-doctor-ctxwin-write-failed",
            &[
                ("provider_ref", "groq.alias2"),
                ("error", "simulated write failure"),
            ][..],
        )];
        for pair in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
        ] {
            let (locale_source, locale) = (pair.0, pair.1);
            for (key, args) in cases {
                let value = format_ftl_message(locale_source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                assert!(
                    value.contains("groq.alias2"),
                    "{key} in {locale} should inline provider_ref; got: {value:?}"
                );
                assert!(
                    value.contains("simulated write failure"),
                    "{key} in {locale} should inline error; got: {value:?}"
                );
            }
        }
    }

    #[test]
    fn plugin_egress_grant_ceremony_strings_format_in_every_locale() {
        // The grant ceremony is the one moment an operator is told what
        // network reach a plugin was granted, and the `{$command}` argument is
        // the literal `zeroclaw config set plugins.entries.<zpi1_key>...`
        // invocation they are expected to run. A catalogue that drops the key
        // ships the raw `{key}` sentinel; one that drops the placeholder ships
        // a command the operator cannot execute. Assert both, in every shipped
        // catalogue.
        let key = "zpi1_WyJ3ZWF0aGVyLXRvb2wiLCJ0b29sIiwid2VhdGhlci10b29sIl0";
        let command = format!("zeroclaw config set plugins.entries.{key}.egress_hosts \"a.test\"");
        /// One catalogue assertion: key, the args it is formatted with, and
        /// the substrings the rendered value must contain.
        type EgressStringCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);

        let cases: [EgressStringCase<'_>; 18] = [
            (
                "cli-plugin-egress-seeded",
                &[("name", "weather-tool"), ("count", "2")],
                &["weather-tool", "2"],
            ),
            (
                "cli-plugin-egress-destination",
                &[("host", "api.example.com")],
                &["api.example.com"],
            ),
            (
                "cli-plugin-egress-edit-command",
                &[("command", command.as_str())],
                &[command.as_str()],
            ),
            (
                "cli-plugin-egress-declared-not-granted",
                &[("name", "weather-tool"), ("count", "1")],
                &["weather-tool", "1"],
            ),
            (
                "cli-plugin-egress-added",
                &[("host", "api2.example.com")],
                &["api2.example.com"],
            ),
            (
                "cli-plugin-egress-apply-command",
                &[("command", command.as_str())],
                &[command.as_str()],
            ),
            (
                "cli-plugin-egress-granted-not-declared",
                &[("name", "weather-tool"), ("count", "1")],
                &["weather-tool", "1"],
            ),
            (
                "cli-plugin-egress-removed",
                &[("host", "gitea.internal.test")],
                &["gitea.internal.test"],
            ),
            (
                "cli-plugin-egress-never-extended",
                &[("name", "weather-tool")],
                &["weather-tool"],
            ),
            (
                "cli-plugin-egress-gap",
                &[
                    ("name", "weather-tool"),
                    ("hosts", "api2.example.com"),
                    ("command", command.as_str()),
                ],
                &["weather-tool", "api2.example.com", command.as_str()],
            ),
            // The legacy-row arm of the same diagnostic. Its first line must
            // NOT carry `{$command}`: the command only works after the rename,
            // so the ordered steps below own it.
            (
                "cli-plugin-egress-gap-legacy",
                &[("name", "weather-tool"), ("hosts", "api2.example.com")],
                &["weather-tool", "api2.example.com"],
            ),
            // A catalogue that drops `{$legacy}` or `{$key}` ships a rename
            // instruction naming neither the row to rename nor the name to
            // give it, which is worse than no instruction at all.
            (
                "cli-plugin-egress-migrate-step",
                &[
                    ("name", "weather-tool"),
                    ("legacy", "weather-tool"),
                    ("key", key),
                ],
                &["weather-tool", key],
            ),
            (
                "cli-plugin-egress-grant-step",
                &[("command", command.as_str())],
                &[command.as_str()],
            ),
            // The migrate-only arm: the authored grant already covers the
            // declaration, so the rename alone restores reach. Like the legacy
            // headline it must name both the row to rename and the key to give
            // it, and (asserted below) it must never carry a grant command.
            (
                "cli-plugin-egress-legacy-inert",
                &[
                    ("name", "weather-tool"),
                    ("legacy", "weather-tool"),
                    ("key", key),
                ],
                &["weather-tool", key],
            ),
            // A granted entry the runtime rejects. The canonical arm carries
            // the repair command inline; the legacy arm must not, because the
            // command only resolves after the rename (asserted below).
            (
                "cli-plugin-egress-invalid-grant",
                &[
                    ("name", "weather-tool"),
                    ("reason", "entry \"*.com\" wildcards a single-label suffix"),
                    ("command", command.as_str()),
                ],
                &["weather-tool", "*.com", command.as_str()],
            ),
            (
                "cli-plugin-egress-invalid-grant-legacy",
                &[
                    ("name", "weather-tool"),
                    ("reason", "entry \"*.com\" wildcards a single-label suffix"),
                ],
                &["weather-tool", "*.com"],
            ),
            // Printed when the command repairs the hosts but a private
            // carve-out would still be refused: it must name the row's
            // `egress_allow_private` path so the operator can fix it by hand.
            (
                "cli-plugin-egress-repair-incomplete",
                &[
                    ("name", "weather-tool"),
                    ("reason", "entry \"other.example.com\" is not granted"),
                    ("key", key),
                ],
                &["weather-tool", key, "egress_allow_private"],
            ),
            // A deployment-wide refusal names its own config paths, verbatim
            // in every catalogue, and never a row repair.
            (
                "cli-plugin-egress-deployment-rejected",
                &[("reason", "invalid NAT64 prefix configuration")],
                &[
                    "security.nat64_prefixes",
                    "plugins.limits.max_connections_per_instance",
                ],
            ),
        ];

        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for (key_name, args, must_contain) in &cases {
                let value = format_ftl_message(source, locale, key_name, args)
                    .unwrap_or_else(|| panic!("{key_name} should format in {locale}"));
                assert!(
                    !value.trim().is_empty(),
                    "{key_name} must not be empty in {locale}"
                );
                for needle in *must_contain {
                    assert!(
                        value.contains(needle),
                        "{key_name} in {locale} must inline {needle:?}; got: {value:?}"
                    );
                }
            }

            // The legacy-row headline must not carry the grant command itself.
            // That command only resolves after the rename, so a catalogue that
            // folds it back into the headline hands the operator the failing
            // step before the one that makes it work.
            let headline = format_ftl_message(
                source,
                locale,
                "cli-plugin-egress-gap-legacy",
                &[("name", "weather-tool"), ("hosts", "api2.example.com")],
            )
            .unwrap_or_else(|| panic!("cli-plugin-egress-gap-legacy should format in {locale}"));
            assert!(
                !headline.contains("zeroclaw config set"),
                "cli-plugin-egress-gap-legacy in {locale} must leave the grant \
                 command to the ordered steps; got: {headline:?}"
            );

            // The migrate-only headline exists precisely because nothing is
            // left to grant after the rename: a catalogue that folds a
            // `config set` into it would hand the operator a command that
            // replaces a list they already have right.
            let inert = format_ftl_message(
                source,
                locale,
                "cli-plugin-egress-legacy-inert",
                &[
                    ("name", "weather-tool"),
                    ("legacy", "weather-tool"),
                    ("key", key),
                ],
            )
            .unwrap_or_else(|| panic!("cli-plugin-egress-legacy-inert should format in {locale}"));
            assert!(
                !inert.contains("zeroclaw config set"),
                "cli-plugin-egress-legacy-inert in {locale} must not offer a grant \
                 command; got: {inert:?}"
            );

            let invalid_legacy = format_ftl_message(
                source,
                locale,
                "cli-plugin-egress-invalid-grant-legacy",
                &[
                    ("name", "weather-tool"),
                    ("reason", "entry \"*.com\" wildcards a single-label suffix"),
                ],
            )
            .unwrap_or_else(|| {
                panic!("cli-plugin-egress-invalid-grant-legacy should format in {locale}")
            });
            assert!(
                !invalid_legacy.contains("zeroclaw config set"),
                "cli-plugin-egress-invalid-grant-legacy in {locale} must leave the \
                 repair command to the ordered steps; got: {invalid_legacy:?}"
            );
        }
    }

    #[test]
    fn quickstart_plugin_step_strings_format_in_every_locale() {
        // The Quickstart Plugins step is where an operator decides what a
        // publisher's package may reach and whether plugins activate at all.
        // Its lines carry the literal commands that grant a withheld
        // destination or set a property later, and the config paths that
        // explain why an installed tool is inactive. A catalogue that drops a
        // key ships the raw `{key}` sentinel; one that drops a placeholder or
        // translates a path ships an instruction the operator cannot follow.
        // Assert both, in every shipped catalogue.
        let key = "zpi1_WyJ3ZWF0aGVyLXRvb2wiLCJ0b29sIiwid2VhdGhlci10b29sIl0";
        let grant = format!(
            "zeroclaw --config-dir '/srv/zc' config set plugins.entries.{key}.egress_hosts \
             'api.example.com'"
        );
        // A grant with nothing declared is completed by the operator: the
        // command carries no placeholder host and refuses until they append
        // their deployment's hosts.
        let grant_to_complete = format!(
            "zeroclaw --config-dir '/srv/zc' config set --no-interactive \
             'plugins.entries.{key}.egress_hosts'"
        );
        let install_anyway =
            "zeroclaw --config-dir '/srv/zc' plugin install weather-tool --no-verify";
        let remove = "zeroclaw --config-dir '/srv/zc' plugin remove weather-tool";
        let info = "zeroclaw --config-dir '/srv/zc' plugin info weather-tool";
        // A printed command that creates a missing row grants nothing: the
        // declared destinations are granted by a separate command.
        let create_later = format!(
            "printf '%s\\n' '[{{\"op\":\"add\",\"path\":\"/plugins/entries/{key}/egress_hosts\",\
             \"value\":[]}}]' | zeroclaw --config-dir '/srv/zc' config patch -"
        );
        let restart = "zeroclaw --config-dir '/srv/zc' service restart";
        let list = "zeroclaw --config-dir '/srv/zc' plugin list";
        /// One catalogue assertion: key, the args it is formatted with, and
        /// the substrings the rendered value must contain.
        type QuickstartPluginCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);

        let cases: [QuickstartPluginCase<'_>; 48] = [
            // Any failure to fetch the registry index is printed as it reads.
            (
                "cli-quickstart-plugins-registry-unavailable",
                &[("error", "plugin registry returned HTTP 500")],
                &["plugin registry returned HTTP 500"],
            ),
            (
                "cli-quickstart-plugins-choice-installed-other",
                &[
                    ("name", "weather-tool"),
                    ("version", "0.1.0"),
                    ("registry_version", "0.2.0"),
                    ("description", "Forecasts"),
                ],
                &["weather-tool", "0.1.0", "0.2.0", "Forecasts"],
            ),
            // Onboarding refuses an archive it cannot verify, and says which
            // digest the registry entry lacks.
            (
                "cli-quickstart-plugins-no-integrity-hash",
                &[("name", "weather-tool")],
                &["weather-tool", "sha256"],
            ),
            // The package summary names the author as more than the
            // publisher's own claim only under a trusted signature, shows
            // the start of the trusted key it verified against, and names the
            // setting that holds the trusted keys. Anything short of verified
            // is installed only on an explicit yes.
            (
                "cli-quickstart-plugins-about-author-claimed",
                &[("author", "Example Labs")],
                &["Example Labs"],
            ),
            (
                "cli-quickstart-plugins-about-signature-verified",
                &[("key", "0123456789abcdef…")],
                &["0123456789abcdef…"],
            ),
            ("cli-quickstart-plugins-about-signature-unsigned", &[], &[]),
            (
                "cli-quickstart-plugins-about-signature-untrusted",
                &[],
                &["plugins.security.trusted_publisher_keys"],
            ),
            ("cli-quickstart-plugins-about-signature-invalid", &[], &[]),
            (
                "cli-quickstart-plugins-unverified-prompt",
                &[("name", "weather-tool")],
                &["weather-tool"],
            ),
            ("cli-plugin-registry-command-unavailable", &[], &[]),
            (
                "cli-quickstart-plugins-load-check-command-unavailable",
                &[
                    ("name", "weather-tool"),
                    ("error", "failed to load WASM component"),
                ],
                &["weather-tool", "failed to load WASM component"],
            ),
            // Quickstart has no `--no-verify`; a package that does not load
            // names the install command that accepts it anyway, addressed to
            // the configuration Quickstart wrote.
            (
                "cli-quickstart-plugins-load-check-failed",
                &[
                    ("name", "weather-tool"),
                    ("error", "failed to load WASM component"),
                    ("command", install_anyway),
                ],
                &["failed to load WASM component", install_anyway],
            ),
            // A package whose install could not be undone is still installed:
            // the line says why it could not be configured, why undoing that
            // failed, and gives the removal command addressed to the
            // configuration Quickstart wrote.
            (
                "cli-quickstart-plugins-rollback-failed",
                &[
                    ("name", "weather-tool"),
                    ("error", "config file is read-only"),
                    ("rollback_error", "Permission denied (os error 13)"),
                    ("command", remove),
                ],
                &[
                    "weather-tool",
                    "config file is read-only",
                    "Permission denied (os error 13)",
                    remove,
                ],
            ),
            // Quickstart has no `--registry` flag; the default registry's
            // missing index names the environment variable that picks another.
            (
                "cli-quickstart-plugins-registry-unpopulated",
                &[],
                &["ZEROCLAW_PLUGIN_REGISTRY_URL"],
            ),
            // A `[plugins]` section the loader could not read blocks the
            // step, and the line names the section and the file to repair.
            (
                "cli-quickstart-plugins-section-unreadable",
                &[("path", "/srv/zc/config.toml")],
                &["[plugins]", "/srv/zc/config.toml"],
            ),
            // A withheld or missing grant hands back the exact command,
            // because the instance key it addresses is opaque. The withheld
            // line is the install report's, which Quickstart's tool rows
            // reach.
            (
                "cli-plugin-egress-withheld",
                &[
                    ("name", "weather-tool"),
                    ("count", "1"),
                    ("command", grant.as_str()),
                ],
                &["weather-tool", grant.as_str()],
            ),
            (
                "cli-quickstart-plugins-no-declared-hosts",
                &[
                    ("name", "weather-tool"),
                    ("command", grant_to_complete.as_str()),
                ],
                &["weather-tool", grant_to_complete.as_str()],
            ),
            // An installed package missing its row gets the fresh-install
            // decision; skipping it leaves no row. The command that creates
            // one later grants nothing, and the declared destinations get
            // their own grant command, to run once the row exists.
            (
                "cli-quickstart-plugins-missing-row",
                &[("name", "weather-tool")],
                &["weather-tool"],
            ),
            (
                "cli-quickstart-plugins-row-skipped",
                &[("name", "weather-tool"), ("command", create_later.as_str())],
                &["weather-tool", create_later.as_str()],
            ),
            (
                "cli-quickstart-plugins-grant-declared-later",
                &[
                    ("name", "weather-tool"),
                    ("count", "1"),
                    ("command", grant.as_str()),
                ],
                &["weather-tool", grant.as_str()],
            ),
            // Settings Quickstart cannot prompt for point at the command that
            // sets them, verbatim. Settings it could not save are followed by
            // one command per setting, printed apart from the line.
            (
                "cli-quickstart-plugins-config-unsupported",
                &[("name", "weather-tool"), ("keys", "proxy.url")],
                &["weather-tool", "proxy.url", "`zeroclaw config set`"],
            ),
            // A required setting no prompt asks for leaves the schema
            // unsatisfiable, so the line names it before the install choice.
            (
                "cli-quickstart-plugins-config-required-unsupported",
                &[("name", "weather-tool"), ("keys", "proxy url, region")],
                &["weather-tool", "proxy url, region"],
            ),
            (
                "cli-quickstart-plugins-config-defaults-prompt",
                &[("name", "weather-tool")],
                &["weather-tool", "`zeroclaw config set`"],
            ),
            // A required name the schema does not declare: no config entry
            // can satisfy it, so the question names it and offers no
            // `config set` (asserted below).
            (
                "cli-quickstart-plugins-config-undeclared-prompt",
                &[("name", "weather-tool"), ("keys", "region")],
                &["weather-tool", "region"],
            ),
            // A package installed before the run that could not be set up
            // stays installed, and the line says why.
            (
                "cli-quickstart-plugins-kept-not-configured",
                &[
                    ("name", "weather-tool"),
                    ("error", "config file is read-only"),
                ],
                &["weather-tool", "config file is read-only"],
            ),
            (
                "cli-quickstart-plugins-config-save-failed",
                &[
                    ("name", "weather-tool"),
                    ("keys", "api_key, units"),
                    ("error", "config file is read-only"),
                ],
                &["weather-tool", "api_key, units", "config file is read-only"],
            ),
            // The activation consent names the flags it turns on, and a
            // channel it would wake by its config reference.
            (
                "cli-quickstart-plugins-activation-heading",
                &[("settings", "plugins.enabled, plugins.auto_discover")],
                &["plugins.enabled, plugins.auto_discover"],
            ),
            (
                "cli-quickstart-plugins-activation-channel",
                &[("alias", "ops"), ("name", "chat-bridge")],
                &["plugin.ops", "chat-bridge"],
            ),
            // A preview the plugins directory could not confirm says why, so
            // its answer defaulting to no is explained.
            (
                "cli-quickstart-plugins-activation-unverified",
                &[("error", "Not a directory (os error 20)")],
                &["Not a directory (os error 20)"],
            ),
            // Each readiness verdict names the instance key or the config
            // path that holds the instance back.
            (
                "cli-quickstart-plugins-ready",
                &[("name", "weather-tool"), ("key", key)],
                &["weather-tool", key],
            ),
            (
                "cli-quickstart-plugins-ready-plugins-disabled",
                &[("name", "weather-tool")],
                &["weather-tool", "plugins.enabled"],
            ),
            (
                "cli-quickstart-plugins-ready-auto-discover-disabled",
                &[("name", "weather-tool")],
                &["weather-tool", "plugins.auto_discover"],
            ),
            (
                "cli-quickstart-plugins-ready-ceiling",
                &[("name", "weather-tool"), ("max", "16")],
                &["weather-tool", "plugins.max_active_instances", "16"],
            ),
            // A package installed before the run that does not load is never
            // reported active; the line gives the command that shows why.
            (
                "cli-quickstart-plugins-ready-does-not-load",
                &[("name", "weather-tool"), ("command", info)],
                &["weather-tool", info],
            ),
            // An instance whose row the runtime's resolver rejects is never
            // reported active: the resolver's reason is shown, and the
            // required settings it lacks are named.
            (
                "cli-quickstart-plugins-ready-rejected",
                &[
                    ("name", "weather-tool"),
                    (
                        "error",
                        "plugin 'weather-tool' config violates config_schema at '/required'",
                    ),
                ],
                &[
                    "weather-tool",
                    "plugin 'weather-tool' config violates config_schema at '/required'",
                ],
            ),
            (
                "cli-quickstart-plugins-ready-missing-settings",
                &[("name", "weather-tool"), ("keys", "api_key, units")],
                &["weather-tool", "api_key, units"],
            ),
            // A required setting outside the portable grammar gets no printed
            // command; the line says how to set it instead. A required name
            // the schema does not declare cannot be set at all.
            (
                "cli-quickstart-plugins-ready-missing-nonportable",
                &[("name", "weather-tool"), ("keys", "proxy url")],
                &["weather-tool", "proxy url", "`zeroclaw config set`", "128"],
            ),
            (
                "cli-quickstart-plugins-ready-undeclared-required",
                &[("name", "weather-tool"), ("keys", "region")],
                &["weather-tool", "region"],
            ),
            // `config set` resolves only rows that exist, so an instance
            // without the row it is owed gets the command that creates it,
            // and a tool that owns no state is active without one.
            (
                "cli-quickstart-plugins-ready-no-row",
                &[("name", "weather-tool"), ("command", create_later.as_str())],
                &["weather-tool", create_later.as_str()],
            ),
            // A row keyed by the package name from before typed config stands
            // in the instance row's place. The line names the table, that row
            // and the key to rename it to, and gives no command that creates
            // or grants a row (asserted below); when `plugin list` prints the
            // update steps, it gives that command.
            (
                "cli-quickstart-plugins-ready-legacy-row",
                &[
                    ("name", "weather-tool"),
                    ("legacy", "weather-tool"),
                    ("key", key),
                ],
                &["weather-tool", key, "[[plugins.entries]]"],
            ),
            (
                "cli-quickstart-plugins-ready-legacy-row-listed",
                &[
                    ("name", "weather-tool"),
                    ("legacy", "weather-tool"),
                    ("key", key),
                    ("command", list),
                ],
                &["weather-tool", key, "[[plugins.entries]]", list],
            ),
            // A fresh install refused beside that row names the row to
            // rename and its key, and no command that needs the package.
            (
                "cli-quickstart-plugins-legacy-row-refused",
                &[
                    ("name", "weather-tool"),
                    ("legacy", "weather-tool"),
                    ("key", key),
                ],
                &["weather-tool", key, "[[plugins.entries]]", "Quickstart"],
            ),
            (
                "cli-quickstart-plugins-ready-no-entry-needed",
                &[("name", "weather-tool")],
                &["weather-tool"],
            ),
            (
                "cli-quickstart-plugins-apply-failed-state-activated",
                &[("names", "weather-tool, notes-tool")],
                &["weather-tool, notes-tool"],
            ),
            // A failed agent step after the plugin step changed the machine
            // reports what stays instead of claiming nothing on disk changed.
            ("cli-quickstart-plugins-agent-not-created", &[], &[]),
            ("cli-quickstart-plugins-remove-heading", &[], &[]),
            ("cli-quickstart-plugins-fix-and-rerun", &[], &[]),
            // Quickstart never signals a running daemon. The note names the
            // command that restarts the installed service and the one-shot
            // command that reads the new configuration on its next start.
            (
                "cli-quickstart-plugins-restart-note",
                &[("command", restart)],
                &[restart, "`zeroclaw agent`"],
            ),
        ];

        let english_source = include_str!("../locales/en/cli.ftl");
        for (key_name, args, must_contain) in &cases {
            let english = format_ftl_message(english_source, "en", key_name, args)
                .unwrap_or_else(|| panic!("{key_name} should format in en"));
            for (source, locale) in committed_locale_sources() {
                let value = format_ftl_message(source, locale, key_name, args)
                    .unwrap_or_else(|| panic!("{key_name} should format in {locale}"));
                assert!(
                    !value.trim().is_empty(),
                    "{key_name} must not be empty in {locale}"
                );
                for needle in *must_contain {
                    assert!(
                        value.contains(needle),
                        "{key_name} in {locale} must inline {needle:?}; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(
                        value, english,
                        "{key_name} in {locale} is the English string verbatim, so that \
                         catalogue was never translated"
                    );
                }
            }
        }

        // No `config set` can satisfy a schema that requires a name it does
        // not declare, so the question about such a plugin must not offer one.
        for (source, locale) in committed_locale_sources() {
            let unusable = format_ftl_message(
                source,
                locale,
                "cli-quickstart-plugins-config-undeclared-prompt",
                &[("name", "weather-tool"), ("keys", "region")],
            )
            .unwrap_or_else(|| {
                panic!("cli-quickstart-plugins-config-undeclared-prompt should format in {locale}")
            });
            assert!(
                !unusable.contains("config set"),
                "cli-quickstart-plugins-config-undeclared-prompt in {locale} must not offer \
                 `config set`; got: {unusable:?}"
            );

            // Beside a row from before typed config, a created row would share
            // its key once that row is renamed, so neither legacy-row line may
            // offer a command that creates or grants a row.
            for (key_name, args) in [
                (
                    "cli-quickstart-plugins-ready-legacy-row",
                    &[
                        ("name", "weather-tool"),
                        ("legacy", "weather-tool"),
                        ("key", key),
                    ][..],
                ),
                (
                    "cli-quickstart-plugins-ready-legacy-row-listed",
                    &[
                        ("name", "weather-tool"),
                        ("legacy", "weather-tool"),
                        ("key", key),
                        ("command", list),
                    ][..],
                ),
            ] {
                let rename = format_ftl_message(source, locale, key_name, args)
                    .unwrap_or_else(|| panic!("{key_name} should format in {locale}"));
                assert!(
                    !rename.contains("config set") && !rename.contains("config patch"),
                    "{key_name} in {locale} must not offer a command that creates or grants \
                     a row; got: {rename:?}"
                );
            }
        }

        // Every key of the step, not only the cases above, is defined in every
        // catalogue and interpolates exactly the arguments English does. Each
        // argument is a distinct sentinel, so a catalogue that drops or
        // renames a placeholder fails here by name.
        const SENTINELS: [(&str, &str); 21] = [
            ("alias", "@@alias@@"),
            ("author", "@@author@@"),
            ("command", "@@command@@"),
            ("count", "@@count@@"),
            ("description", "@@description@@"),
            ("error", "@@error@@"),
            ("glyph", "@@glyph@@"),
            ("hosts", "@@hosts@@"),
            ("key", "@@key@@"),
            ("keys", "@@keys@@"),
            ("legacy", "@@legacy@@"),
            ("list", "@@list@@"),
            ("max", "@@max@@"),
            ("name", "@@name@@"),
            ("names", "@@names@@"),
            ("path", "@@path@@"),
            ("registry_version", "@@registry_version@@"),
            ("rollback_error", "@@rollback_error@@"),
            ("settings", "@@settings@@"),
            ("summary", "@@summary@@"),
            ("version", "@@version@@"),
        ];
        fn interpolated(value: &str) -> Vec<&'static str> {
            SENTINELS
                .iter()
                .map(|(_, sentinel)| *sentinel)
                .filter(|sentinel| value.contains(sentinel))
                .collect()
        }

        let family: Vec<&str> = english_source
            .lines()
            .filter_map(|line| line.split_once(" = ").map(|(id, _)| id))
            .filter(|id| {
                *id == "cli-quickstart-row-plugins"
                    || *id == "cli-plugin-egress-withheld"
                    || *id == "cli-plugin-registry-command-unavailable"
                    || id.starts_with("cli-quickstart-plugins-")
            })
            .collect();
        for (key_name, _, _) in &cases {
            assert!(
                family.contains(key_name),
                "{key_name} is not a key of the Quickstart plugin step"
            );
        }
        for key_name in &family {
            let english = format_ftl_message(english_source, "en", key_name, &SENTINELS)
                .unwrap_or_else(|| panic!("{key_name} should format in en"));
            for (source, locale) in committed_locale_sources() {
                let value = format_ftl_message(source, locale, key_name, &SENTINELS)
                    .unwrap_or_else(|| panic!("{key_name} should format in {locale}"));
                assert_eq!(
                    interpolated(&value),
                    interpolated(&english),
                    "{key_name} in {locale} must interpolate the arguments en does; got: {value:?}"
                );
            }
        }
    }

    #[test]
    fn status_memory_invalid_label_is_translated_in_every_locale() {
        // `zeroclaw status` shows this when memory.backend names no backend.
        // It must exist in every catalogue and be localized, not English.
        const KEY: &str = "cli-status-memory-invalid";

        let english = format_ftl_message(include_str!("../locales/en/cli.ftl"), "en", KEY, &[])
            .unwrap_or_else(|| panic!("{KEY} should format in en"));
        assert!(english.contains("memory.backend"), "en: {english:?}");

        for (source, locale) in [
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            let value = format_ftl_message(source, locale, KEY, &[])
                .unwrap_or_else(|| panic!("{KEY} should format in {locale}"));
            assert!(
                value.contains("memory.backend"),
                "{KEY} in {locale} must keep the literal config key; got {value:?}"
            );
            assert_ne!(
                value, english,
                "{KEY} in {locale} is the English string verbatim"
            );
        }
    }

    #[test]
    fn channel_approval_group_visibility_warning_is_translated_in_every_locale() {
        // This warning is what tells an operator why a stranger's reply to a
        // group approval token will bounce, so a catalogue that omits it ships
        // the raw `{key}` sentinel into a chat. Assert every shipped catalogue
        // carries it, and that the four localized ones are actually translated
        // rather than copied from `en` — a copy would pass a mere
        // "the key resolves" check while leaving the string un-localized.
        const KEY: &str = "channel-approval-group-visibility-warning";

        let english = format_ftl_message(include_str!("../locales/en/cli.ftl"), "en", KEY, &[])
            .unwrap_or_else(|| panic!("{KEY} should format in en"));
        assert!(
            !english.trim().is_empty(),
            "{KEY} must not be empty in en; got {english:?}"
        );

        for (source, locale) in [
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            let value = format_ftl_message(source, locale, KEY, &[])
                .unwrap_or_else(|| panic!("{KEY} should format in {locale}"));
            assert!(
                !value.trim().is_empty(),
                "{KEY} must not be empty in {locale}; got {value:?}"
            );
            assert_ne!(
                value, english,
                "{KEY} in {locale} is the English string verbatim, so that catalogue was never translated"
            );
        }
    }

    #[test]
    fn delegate_knowledge_init_failure_is_translated_in_every_locale() {
        // Returned to the delegating model when a bounded delegate's target
        // knowledge store cannot be opened; both placeables must survive.
        const KEY: &str = "delegate-knowledge-init-failed";
        let args = [("agent", "target"), ("error", "database is locked")];
        let english = format_ftl_message(include_str!("../locales/en/cli.ftl"), "en", KEY, &args)
            .unwrap_or_else(|| panic!("{KEY} should format in en"));
        for (source, locale) in [
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            let value = format_ftl_message(source, locale, KEY, &args)
                .unwrap_or_else(|| panic!("{KEY} should format in {locale}"));
            for needle in ["target", "database is locked"] {
                assert!(value.contains(needle), "{KEY} in {locale}: {value:?}");
            }
            assert_ne!(
                value, english,
                "{KEY} in {locale} is the English string verbatim"
            );
        }
    }

    #[test]
    fn committed_rename_recovery_warning_is_translated_in_every_locale() {
        const KEY: &str = "cli-alias-rename-recovery-unsupported";
        let english_source = include_str!("../locales/en/cli.ftl");
        assert!(FluentResource::try_new(english_source.to_string()).is_ok());
        let english = format_ftl_message(english_source, "en", KEY, &[])
            .expect("committed rename recovery warning should format in en");
        assert!(!english.trim().is_empty());

        for locale in available_locales()
            .iter()
            .filter(|locale| locale.code != "en")
        {
            let source = builtin_cli_ftl_source(&locale.code)
                .unwrap_or_else(|| panic!("missing embedded CLI catalogue for {}", locale.code));
            assert!(
                FluentResource::try_new(source.to_string()).is_ok(),
                "invalid Fluent CLI catalogue for {}",
                locale.code
            );
            let value = format_ftl_message(source, &locale.code, KEY, &[])
                .unwrap_or_else(|| panic!("{KEY} should format in {}", locale.code));
            assert!(!value.trim().is_empty());
            assert_ne!(
                value, english,
                "{KEY} should be translated in {}",
                locale.code
            );
            // An incomplete disk catalogue must retain the embedded translation.
            let loaded = load_cli_strings_from_sources(
                &locale.code,
                Some(source),
                Some("cli-alias-warn = stale disk catalogue"),
            );
            assert_eq!(loaded.get(KEY), Some(&value));
        }
        let fallback = load_cli_strings_from_sources("de", None, None);
        assert_eq!(fallback.get(KEY), Some(&english));
    }

    #[test]
    fn retired_knowledge_alias_refusals_are_translated_in_every_locale() {
        // These refusals tell an operator why an agent alias cannot be
        // recreated yet. A missing key would print the raw `{key}` marker, and
        // a dropped placeable would hide which alias or failure is meant.
        let args = [("alias", "retired"), ("reason", "database is locked")];
        let cases = [
            ("cli-alias-create-knowledge-retained", &["retired"][..]),
            (
                "cli-alias-create-knowledge-uninspectable",
                &["retired", "database is locked"][..],
            ),
        ];
        for (key, needles) in cases {
            let english =
                format_ftl_message(include_str!("../locales/en/cli.ftl"), "en", key, &args)
                    .unwrap_or_else(|| panic!("{key} should format in en"));
            for needle in needles {
                assert!(english.contains(needle), "{key} in en: {english:?}");
            }
            for (source, locale) in [
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, &args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for needle in needles {
                    assert!(value.contains(needle), "{key} in {locale}: {value:?}");
                }
                assert_ne!(
                    value, english,
                    "{key} in {locale} is the English string verbatim"
                );
            }
        }
    }

    #[test]
    fn zulip_channel_strings_keep_commands_and_emoji_in_all_locales() {
        // The commands and emoji names are what the Zulip channel matches on
        // replies and reactions, so a translation must carry them verbatim.
        let cases = [
            ("channel-zulip-approval-approved", &[][..], &["✅"][..]),
            (
                "channel-zulip-approval-approved-session",
                &[][..],
                &["✅"][..],
            ),
            ("channel-zulip-approval-denied", &[][..], &["❌"][..]),
            ("channel-zulip-approval-expired", &[][..], &["⏱"][..]),
            ("channel-zulip-approval-unreachable", &[][..], &["❌"][..]),
            (
                "channel-zulip-approval-reminder",
                &[
                    ("tokens", "`ab12`"),
                    ("approve_emoji", "check"),
                    ("deny_emoji", "cross_mark"),
                    ("yes_command", "ab12 yes"),
                    ("no_command", "ab12 no"),
                ][..],
                &[
                    "`ab12`",
                    ":check:",
                    ":cross_mark:",
                    "`ab12 yes`",
                    "`ab12 no`",
                ][..],
            ),
            ("channel-zulip-gate-choice-approve", &[][..], &[][..]),
            ("channel-zulip-gate-choice-deny", &[][..], &[][..]),
            ("channel-zulip-gate-details", &[][..], &[][..]),
            (
                "channel-zulip-gate-reply-hint",
                &[
                    ("approve_command", "approve run-1"),
                    ("deny_command", "deny run-1"),
                ][..],
                &["`approve run-1`", "`deny run-1`"][..],
            ),
            (
                "channel-zulip-unknown-user",
                &[("id", "42")][..],
                &["42"][..],
            ),
        ];

        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for &(key, args, expected_parts) in &cases {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                assert!(!value.trim().is_empty(), "{key} is empty in {locale}");
                for &expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn daemon_startup_cli_strings_format_in_all_locales() {
        let url = "http://127.0.0.1:42617";
        let path = "/tmp/zeroclaw-test/daemon.sock";
        let cases = [
            ("cli-daemon-starting-title", &[][..], &["ZeroClaw"][..]),
            ("cli-daemon-starting-detail", &[][..], &[][..]),
            ("cli-daemon-started-title", &[][..], &["ZeroClaw"][..]),
            (
                "cli-daemon-started-gateway",
                &[("url", url)][..],
                &[url][..],
            ),
            (
                "cli-daemon-started-socket",
                &[("path", path)][..],
                &[path][..],
            ),
            ("cli-daemon-started-pairing", &[][..], &[][..]),
            ("cli-daemon-started-stop", &[][..], &["Ctrl+C"][..]),
        ];

        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for &(key, args, expected_parts) in &cases {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for &expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn bootstrap_truncation_cli_strings_format_in_all_locales() {
        let alias = "alpha";
        let file = "AGENTS.md";
        let cases = [
            (
                "cli-doctor-bootstrap-file-truncated-compact",
                &[
                    ("alias", alias),
                    ("file", file),
                    ("retained", "6000"),
                    ("total", "13985"),
                    ("discarded", "7985"),
                    ("limit", "6000"),
                    ("profile", "nightly"),
                ][..],
                &[
                    alias,
                    file,
                    "6000",
                    "13985",
                    "7985",
                    "compact_context = false",
                    "nightly",
                ][..],
            ),
            (
                "cli-doctor-bootstrap-file-truncated-compact-no-profile",
                &[
                    ("alias", alias),
                    ("file", file),
                    ("retained", "6000"),
                    ("total", "13985"),
                    ("discarded", "7985"),
                    ("limit", "6000"),
                ][..],
                &[
                    alias,
                    file,
                    "6000",
                    "13985",
                    "7985",
                    "compact_context = false",
                    "runtime_profile = \"<name>\"",
                ][..],
            ),
            (
                "cli-doctor-bootstrap-file-truncated",
                &[
                    ("alias", alias),
                    ("file", file),
                    ("retained", "20000"),
                    ("total", "20500"),
                    ("discarded", "500"),
                    ("limit", "20000"),
                ][..],
                &[alias, file, "20000", "20500", "500", "20000"][..],
            ),
        ];

        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for &(key, args, expected_parts) in &cases {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for &expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn skill_wrapper_refusal_formats_in_all_locales() {
        let args = [("tool", "ops__fetch"), ("target", "http_request")];
        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            let value = format_ftl_message(source, locale, "skill-tool-target-excluded", &args)
                .unwrap_or_else(|| panic!("skill-tool-target-excluded should format in {locale}"));
            for expected in ["ops__fetch", "http_request"] {
                assert!(
                    value.contains(expected),
                    "skill-tool-target-excluded in {locale} should preserve {expected:?}; got: {value:?}"
                );
            }
        }
    }

    #[test]
    fn cli_approval_prompt_strings_format_in_all_locales() {
        let tool = "shell";
        let cases = [
            ("cli-approval-request", &["shell"][..]),
            ("cli-approval-prompt", &["shell", "[Y]", "[N]", "[A]"][..]),
            ("cli-approval-prompt-yesno", &["[Y]", "[N]"][..]),
        ];

        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for (key, expected_parts) in cases {
                let value = format_ftl_message(source, locale, key, &[("tool", tool)])
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
                if matches!(key, "cli-approval-prompt" | "cli-approval-prompt-yesno") {
                    assert!(
                        value.ends_with(' ') && !value.ends_with("  "),
                        "{key} in {locale} should end with exactly one space; got: {value:?}"
                    );
                }
            }
        }

        let english = include_str!("../locales/en/cli.ftl");
        assert_eq!(
            format_ftl_message(english, "en", "cli-approval-request", &[("tool", tool)]).as_deref(),
            Some("🔧 Agent wants to execute: shell")
        );
        assert_eq!(
            format_ftl_message(english, "en", "cli-approval-prompt", &[("tool", tool)]).as_deref(),
            Some("   [Y]es / [N]o / [A]lways for shell: ")
        );
        assert_eq!(
            format_ftl_message(english, "en", "cli-approval-prompt-yesno", &[]).as_deref(),
            Some("   [Y]es / [N]o: ")
        );
    }

    #[test]
    fn session_prompt_approval_domain_has_a_translation_in_every_builtin_locale() {
        let english = include_str!("../locales/en/cli.ftl");
        let key = "session-prompt-approval-domain";
        let english_domain = format_ftl_message(english, "en", key, &[]).unwrap();
        for locale in available_locales() {
            let source = if locale.code == "en" {
                english
            } else {
                builtin_cli_ftl_source(&locale.code).unwrap()
            };
            // Query the locale's own embedded catalogue, not the fallback
            // loader: an English fallback must not conceal a missing entry.
            let text = format_ftl_message(source, &locale.code, key, &[])
                .unwrap_or_else(|| panic!("{key} missing in {}", locale.code));
            assert!(!text.trim().is_empty());
            if locale.code != "en" {
                assert_ne!(text, english_domain);
            }
        }
    }

    #[test]
    fn session_prompt_integrity_refusals_load_from_english_fallback() {
        let english = include_str!("../locales/en/cli.ftl");
        for key in [
            "session-prompt-system-message-missing",
            "session-prompt-request-context-changed",
        ] {
            let expected = format_ftl_message(english, "en", key, &[])
                .expect("integrity refusal must have an English source");
            assert!(!expected.trim().is_empty());
            for locale in available_locales() {
                // Absent translations follow the documented embedded-English
                // fallback; no process-global locale or disk source is changed.
                let loaded = load_cli_strings_from_sources(&locale.code, None, None);
                assert_eq!(loaded.get(key), Some(&expected), "{}: {key}", locale.code);
            }
        }
    }

    #[test]
    fn session_prompt_budget_refusal_formats_catalogue_fallback_and_override() {
        let key = "session-prompt-required-context-over-budget";
        for locale in available_locales() {
            let sources = CliFtlSources {
                locale: locale.code.clone(),
                disk: None,
                builtin: None,
            };
            let text = format_cli_string_with_args(&sources, key, &[("limit", "42")])
                .expect("budget refusal must have an English fallback with its limit");
            assert!(text.contains("max_system_prompt_chars (42)"));
        }
        let translated = get_disk_override_cli_string_for_test(
            "fr",
            "session-prompt-required-context-over-budget = Limite { $limit } atteinte.",
            key,
            &[("limit", "42")],
        );
        assert_eq!(translated, "Limite 42 atteinte.");
    }

    #[test]
    fn session_prompt_context_refusal_preserves_each_locale() {
        let key = "session-prompt-context-unavailable";
        for (locale, tools) in [
            ("en", include_str!("../locales/en/tools.ftl")),
            ("es", include_str!("../locales/es/tools.ftl")),
            ("fr", include_str!("../locales/fr/tools.ftl")),
            ("ja", include_str!("../locales/ja/tools.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/tools.ftl")),
        ] {
            let source = if locale == "en" {
                include_str!("../locales/en/cli.ftl")
            } else {
                builtin_cli_ftl_source(locale).expect("locale must have a built-in CLI catalog")
            };
            let refusal =
                format_ftl_message(tools, locale, "tool-session-prompt-error-no-context", &[])
                    .expect("locale must define the existing tool refusal");
            let expected = format!("Error: {refusal}");
            let actual = format_ftl_message(source, locale, key, &[])
                .unwrap_or_else(|| panic!("{locale}: {key} must not use English fallback"));
            assert_eq!(actual, expected, "{locale}: preserve the existing refusal");
            let loaded = load_cli_strings_from_sources(locale, Some(source), None);
            assert_eq!(loaded.get(key), Some(&expected), "{locale}: CLI loader");
        }
    }

    #[test]
    fn session_prompt_approval_messages_format_in_every_locale() {
        for locale in available_locales() {
            let sources = load_cli_ftl_sources(locale.code.as_str());
            for key in [
                "session-prompt-approval-description",
                "session-prompt-approval-domain",
                "session-prompt-approval-binding-failed",
                "session-prompt-approval-manager-unavailable",
                "session-prompt-approval-channel-unavailable",
                "session-prompt-approval-runtime-denial",
                "session-prompt-approval-not-granted",
            ] {
                let text = format_cli_string_with_args(&sources, key, &[])
                    .unwrap_or_else(|| panic!("{key} missing in {}", locale.code));
                assert!(!text.trim().is_empty());
            }
            let reason = "synthetic-denial-reason";
            let output = format_cli_string_with_args(
                &sources,
                "session-prompt-approval-denied",
                &[("reason", reason)],
            )
            .unwrap();
            assert!(output.contains(reason));
        }
    }

    #[test]
    fn channel_compile_guidance_cli_strings_format_from_fluent() {
        let cases = [
            (
                "cli-selftest-channel-config-uncompiled",
                &[("compiled", "4"), ("configured", "1"), ("names", "Slack")][..],
                ["4", "1", "Slack"].as_slice(),
            ),
            (
                "cli-update-prebuilt-channel-note",
                &[][..],
                ["Slack", "channel-*"].as_slice(),
            ),
            (
                "cli-channels-not-compiled-entry",
                &[("name", "Slack")][..],
                ["Slack"].as_slice(),
            ),
        ];

        for locale in available_locales() {
            let sources = load_cli_ftl_sources(locale.code.as_str());
            for (key, args, expected_parts) in cases {
                let value = format_cli_string_with_args(&sources, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {}", locale.code));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{} in {} should preserve {expected:?}",
                        key,
                        locale.code
                    );
                }
                if key == "cli-update-prebuilt-channel-note" {
                    assert!(
                        !value.contains("Discord"),
                        "{} in {} should not mention Discord because it is in default-channels",
                        key,
                        locale.code
                    );
                }
            }
        }
    }

    #[test]
    fn config_set_value_prompt_formats_in_every_builtin_locale() {
        let key = "cli-config-value-prompt";
        let path = "providers.models.openai.example.api_key";
        let english = format!("Enter value for {path}");

        for locale in available_locales() {
            let source = if locale.code == "en" {
                include_str!("../locales/en/cli.ftl")
            } else {
                builtin_cli_ftl_source(&locale.code)
                    .unwrap_or_else(|| panic!("missing built-in CLI catalogue for {}", locale.code))
            };
            let prompt = format_ftl_message(source, &locale.code, key, &[("path", path)])
                .unwrap_or_else(|| panic!("{key} should format in {}", locale.code));
            assert!(
                prompt.contains(path),
                "{} should include the path",
                locale.code
            );
            if locale.code == "en" {
                assert_eq!(prompt, english);
            } else {
                assert_ne!(
                    prompt, english,
                    "{} should localize the prompt",
                    locale.code
                );
            }
        }
    }

    /// Every client shows this refusal, so no locale may drop the port or fall
    /// back to English.
    #[test]
    fn gateway_port_refusal_is_translated_in_every_locale() {
        let key = "gateway-port-unavailable";
        let args = [("port", "42618")];
        let english = get_english_cli_string_with_args(key, &args);
        assert_eq!(
            english,
            "The gateway could not move to port 42618, so nothing was saved. The daemon log has the cause."
        );
        for locale in available_locales() {
            if locale.code == "en" {
                continue;
            }
            let source = builtin_cli_ftl_source(&locale.code)
                .unwrap_or_else(|| panic!("missing built-in CLI catalogue for {}", locale.code));
            let refusal = format_ftl_message(source, &locale.code, key, &args)
                .unwrap_or_else(|| panic!("{key} should format in {}", locale.code));
            assert!(refusal.contains("42618"), "{}: {refusal}", locale.code);
            assert_ne!(refusal, english, "{}", locale.code);
        }
    }

    #[test]
    fn plugin_config_entry_key_formats_in_every_builtin_locale() {
        let args = [("capability", "Tool"), ("key", "zpi1_fixture")];
        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            let value = format_ftl_message(source, locale, "cli-plugin-config-entry-key", &args)
                .unwrap_or_else(|| panic!("plugin config entry key should format in {locale}"));
            assert!(value.contains("Tool"));
            assert!(value.contains("zpi1_fixture"));
        }
    }

    /// `plugin update` prints the commands, names and paths the operator acts
    /// on, so every locale must keep them intact, and no locale may ship the
    /// English text in place of a translation.
    #[test]
    fn plugin_update_cli_strings_are_translated_in_every_locale() {
        const NAME: &str = "tool-fixture";
        const VERSION: &str = "2.0.0";
        const ERROR: &str = "failed to instantiate: type mismatch";
        const COMMAND: &str = "zeroclaw --config-dir '/cfg' plugin update 'tool-fixture@2.0.0' --allow 'permission:http_client'";
        const KEY: &str = "zpi1_WyJ0b29sLWZpeHR1cmUiXQ";
        const DISPLACED: &str =
            "/plugins/.tool-fixture.replacing-v1-0123456789abcdef0123456789abcdef/package";
        const UPDATE: &str = "zeroclaw --config-dir '/cfg' plugin update 'tool-fixture'";
        const LOCAL: &str =
            "zeroclaw --config-dir '/cfg' plugin update 'tool-fixture' --from '<dir>'";
        // Neither displaced-note command contains the other, so each is checked.
        const FROM_REGISTRY: &str = "zeroclaw --config-dir '/cfg' plugin update 'tool-fixture' --registry 'https://r.example/i.json'";
        const INSTALL: &str = "zeroclaw --config-dir '/cfg' plugin install '/work/tool-fixture'";

        type ParityCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);
        let cases: &[ParityCase] = &[
            ("cli-plugin-command-unavailable", &[], &[]),
            (
                "cli-plugin-displaced-command-unavailable",
                &[("name", NAME)],
                &[NAME],
            ),
            (
                "cli-plugin-not-installed-command-unavailable",
                &[("name", NAME)],
                &[NAME],
            ),
            (
                "cli-plugin-interrupted-command-unavailable",
                &[("name", NAME), ("error", ERROR), ("preserved", DISPLACED)],
                &[NAME, ERROR, DISPLACED],
            ),
            (
                "cli-plugin-install-already-installed",
                &[("name", NAME), ("command", COMMAND)],
                &[NAME, COMMAND],
            ),
            (
                "cli-plugin-list-displaced",
                &[("name", NAME), ("command", FROM_REGISTRY), ("local", LOCAL)],
                &[NAME, FROM_REGISTRY, LOCAL],
            ),
            ("cli-plugin-about", &[], &["WASM"]),
            ("cli-plugin-update-about", &[], &[]),
            ("cli-plugin-update-usage-from", &[], &["--from"]),
            (
                "cli-plugin-update-usage-allow",
                &[],
                &["--allow", "--allow-token"],
            ),
            (
                "cli-plugin-update-usage-allow-item",
                &[("item", "grant:x")],
                &[
                    "grant:x",
                    "--allow",
                    "--allow-token",
                    "permission:<name>",
                    "capability:<name>",
                    "provides:<id>",
                    "publisher:<key>",
                ],
            ),
            ("cli-plugin-update-checking", &[], &[]),
            (
                "cli-plugin-update-restored",
                &[("name", NAME), ("version", VERSION)],
                &[NAME, VERSION],
            ),
            (
                "cli-plugin-update-restored-not-admitted",
                &[("path", DISPLACED)],
                &[DISPLACED, "`zeroclaw plugin list --verbose`"],
            ),
            (
                "cli-plugin-update-updated",
                &[("name", NAME), ("from", "1.0.0"), ("to", VERSION)],
                &[NAME, "1.0.0", VERSION],
            ),
            (
                "cli-plugin-update-downgraded",
                &[("name", NAME), ("from", VERSION), ("to", "1.2.5")],
                &[NAME, VERSION, "1.2.5"],
            ),
            (
                "cli-plugin-update-reinstalled",
                &[("name", NAME), ("version", VERSION)],
                &[NAME, VERSION],
            ),
            (
                "cli-plugin-update-up-to-date",
                &[("name", NAME), ("version", VERSION)],
                &[NAME, VERSION],
            ),
            ("cli-plugin-update-not-listed", &[("name", NAME)], &[NAME]),
            (
                "cli-plugin-update-needs-approval",
                &[("name", NAME), ("version", VERSION)],
                &[NAME, VERSION],
            ),
            (
                "cli-plugin-update-approval-command",
                &[("command", COMMAND)],
                &[COMMAND],
            ),
            (
                "cli-plugin-update-not-installed",
                &[("name", NAME), ("command", INSTALL)],
                &[NAME, INSTALL],
            ),
            (
                "cli-plugin-update-failed",
                &[("name", NAME), ("error", ERROR)],
                &[NAME, ERROR],
            ),
            (
                "cli-plugin-update-failed-kept",
                &[("name", NAME), ("error", ERROR), ("version", VERSION)],
                &[NAME, ERROR, VERSION],
            ),
            (
                "cli-plugin-update-legacy-row",
                &[("name", NAME), ("version", VERSION)],
                &[NAME, VERSION],
            ),
            (
                "cli-plugin-update-interrupted",
                &[
                    ("name", NAME),
                    ("error", ERROR),
                    ("preserved", DISPLACED),
                    ("command", UPDATE),
                ],
                &[NAME, ERROR, DISPLACED, UPDATE],
            ),
            (
                "cli-plugin-update-not-in-registry",
                &[("spec", "tool-fixture@9.9.9")],
                &["tool-fixture@9.9.9"],
            ),
            (
                "cli-plugin-update-does-not-load",
                &[("error", ERROR)],
                &[ERROR],
            ),
            (
                "cli-plugin-update-displaced-ambiguous",
                &[("name", NAME), ("paths", DISPLACED)],
                &[NAME, DISPLACED],
            ),
            (
                "cli-plugin-update-displaced-occupied",
                &[
                    ("displaced", DISPLACED),
                    ("occupant", "/plugins/tool-fixture"),
                ],
                &[DISPLACED, "/plugins/tool-fixture"],
            ),
            (
                "cli-plugin-update-config-rejected",
                &[
                    ("name", NAME),
                    ("version", VERSION),
                    ("key", KEY),
                    ("error", ERROR),
                ],
                &[NAME, VERSION, KEY, ERROR],
            ),
            (
                "cli-plugin-update-leftover",
                &[("name", NAME), ("path", DISPLACED), ("error", ERROR)],
                &[NAME, DISPLACED, ERROR],
            ),
            (
                "cli-plugin-update-summary",
                &[
                    ("updated", "11"),
                    ("current", "12"),
                    ("skipped", "13"),
                    ("failed", "14"),
                ],
                &["11", "12", "13", "14"],
            ),
            ("cli-plugin-update-restart", &[], &[]),
            ("cli-plugin-update-failed-exit", &[("count", "14")], &["14"]),
        ];

        let english_source = include_str!("../locales/en/cli.ftl");
        for (key, args, expected_parts) in cases {
            let english = format_ftl_message(english_source, "en", key, args)
                .unwrap_or_else(|| panic!("{key} should format in en"));
            for (source, locale) in [
                (include_str!("../locales/en/cli.ftl"), "en"),
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in *expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(
                        value, english,
                        "{key} in {locale} is the English string verbatim, so that catalogue was never translated"
                    );
                }
            }
        }

        // The approval row is the same symbol in every locale.
        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            assert_eq!(
                format_ftl_message(
                    source,
                    locale,
                    "cli-plugin-update-approval-item",
                    &[("item", "permission:http_client")]
                )
                .as_deref(),
                Some("+ permission:http_client"),
                "cli-plugin-update-approval-item in {locale}"
            );
        }
    }

    /// The channel instance lines of `plugin info`, `plugin remove`,
    /// `plugin bind` and `plugin install --channel-alias`: the binding
    /// ceremony's outcome and refusals, and the readiness report.
    ///
    /// Every one names a `[channels.plugin.<alias>]` binding, a config path,
    /// a flag or a command the operator has to find or run, so every
    /// catalogue must keep those literal: the binding in its config spelling,
    /// `plugin.<alias>`, the `[channels.plugin.<alias>]` table and the
    /// `[[plugins.entries]]` row, the `--egress` flags, the config paths, the
    /// `ALIAS` word a printed `plugin bind` command carries until the operator
    /// replaces it, and the printed command whole. A catalogue that omits a
    /// key ships the raw `{key}` sentinel, and one that copies English ships
    /// an untranslated line; both fail here.
    #[test]
    fn plugin_channel_instance_cli_strings_are_translated_in_every_locale() {
        const ALIAS: &str = "operations";
        const KEY: &str = "zpi1_fixture";
        const PACKAGE: &str = "chat-bridge";
        const OWNER: &str = "other-bridge";
        const BINDING: &str = "plugin.operations";
        const TABLE: &str = "[channels.plugin.operations]";
        const ROW: &str = "[[plugins.entries]]";
        const GRANTS: &str = "api.example.com; private: 10.0.0.5";
        const HOSTS: &str = "api.example.com, irc.example.net";
        const PERMISSIONS: &str = "http_client, config_read";
        const PROPERTY: &str = "api_token";
        const REASON: &str = "alias 'Ops' must start with a lowercase letter or digit";
        const ERROR: &str = "plugin 'chat-bridge' config violates config_schema at '/required'";
        const COMMAND: &str = "zeroclaw --config-dir '/srv/zc' config set 'plugins.enabled' 'true'";
        const PLACEHOLDER: &str = "ALIAS";

        /// One parity case: the Fluent key, its arguments, and the substrings
        /// every locale's rendering must contain.
        type ParityCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);
        let cases: [ParityCase; 40] = [
            (
                "cli-plugin-config-entry-key-channel",
                &[("alias", ALIAS), ("key", KEY)],
                &[BINDING, KEY],
            ),
            (
                "cli-plugin-removed-binding-kept",
                &[("name", PACKAGE), ("alias", ALIAS), ("table", TABLE)],
                &[BINDING, TABLE, PACKAGE],
            ),
            (
                "cli-plugin-removed-channel-grant-kept",
                &[
                    ("name", PACKAGE),
                    ("alias", ALIAS),
                    ("key", KEY),
                    ("grants", GRANTS),
                ],
                &[BINDING, KEY, GRANTS, PACKAGE, ROW],
            ),
            (
                "cli-plugin-channel-bound",
                &[("alias", ALIAS), ("name", PACKAGE)],
                &[BINDING, PACKAGE],
            ),
            (
                "cli-plugin-channel-binding-kept",
                &[("alias", ALIAS), ("name", PACKAGE)],
                &[BINDING, PACKAGE],
            ),
            (
                "cli-plugin-channel-not-provided",
                &[("name", PACKAGE), ("alias", ALIAS)],
                &[PACKAGE, BINDING],
            ),
            (
                "cli-plugin-channel-invalid-alias",
                &[("alias", "Ops"), ("reason", REASON)],
                &["Ops", REASON],
            ),
            (
                "cli-plugin-channel-alias-owned",
                &[("alias", ALIAS), ("owner", OWNER), ("name", PACKAGE)],
                &[BINDING, OWNER, PACKAGE, TABLE],
            ),
            (
                "cli-plugin-channel-config-degraded",
                &[("alias", ALIAS), ("section", "channels.plugin")],
                &[BINDING, "[channels.plugin]"],
            ),
            (
                "cli-plugin-channel-egress-decision-required",
                &[
                    ("name", PACKAGE),
                    ("alias", ALIAS),
                    ("count", "2"),
                    ("hosts", HOSTS),
                ],
                &[
                    PACKAGE,
                    BINDING,
                    "2",
                    HOSTS,
                    "`--egress declared`",
                    "`--egress none`",
                ],
            ),
            (
                "cli-plugin-channel-egress-withheld",
                &[("alias", ALIAS), ("hosts", HOSTS), ("command", COMMAND)],
                &[BINDING, "--egress none", HOSTS, COMMAND],
            ),
            (
                "cli-plugin-channel-egress-nothing-declared",
                &[("name", PACKAGE), ("alias", ALIAS), ("command", COMMAND)],
                &[PACKAGE, BINDING, COMMAND],
            ),
            (
                "cli-plugin-channel-egress-flag-ignored",
                &[("alias", ALIAS)],
                &["--egress", BINDING],
            ),
            (
                "cli-plugin-channel-permissions",
                &[("alias", ALIAS), ("permissions", PERMISSIONS)],
                &[BINDING, PERMISSIONS],
            ),
            (
                "cli-plugin-channel-permissions-none",
                &[("alias", ALIAS)],
                &[BINDING],
            ),
            (
                "cli-plugin-channel-row-missing",
                &[("alias", ALIAS), ("command", COMMAND)],
                &[BINDING, COMMAND],
            ),
            (
                "cli-plugin-channel-row-missing-declared",
                &[("alias", ALIAS), ("hosts", HOSTS)],
                &[BINDING, HOSTS, "`--egress declared`", "`--egress none`"],
            ),
            (
                "cli-plugin-channel-row-missing-invalid-alias",
                &[
                    ("alias", "ops-team"),
                    ("reason", REASON),
                    ("table", "[channels.plugin.ops-team]"),
                ],
                &[
                    "plugin.ops-team",
                    "[channels.plugin.ops-team]",
                    "`plugin bind`",
                    REASON,
                ],
            ),
            (
                "cli-plugin-channel-alias-unkeyed",
                &[
                    ("alias", "op\\u{1b}s"),
                    ("name", PACKAGE),
                    ("reason", REASON),
                    ("table", "[channels.plugin.\"op\\u{1b}s\"]"),
                ],
                &[
                    "plugin.op\\u{1b}s",
                    "[channels.plugin.\"op\\u{1b}s\"]",
                    PACKAGE,
                    REASON,
                ],
            ),
            (
                "cli-plugin-channel-required-config",
                &[("alias", ALIAS), ("count", "3")],
                &[BINDING, "3"],
            ),
            (
                "cli-plugin-channel-required-key-set",
                &[("key", PROPERTY)],
                &[PROPERTY],
            ),
            (
                "cli-plugin-channel-required-key-missing",
                &[("key", PROPERTY), ("command", COMMAND)],
                &[PROPERTY, COMMAND],
            ),
            (
                "cli-plugin-channel-required-secret-missing",
                &[("key", PROPERTY), ("command", COMMAND)],
                &[PROPERTY, COMMAND],
            ),
            (
                "cli-plugin-channel-required-key-unaddressable",
                &[("key", "$(id)"), ("row", KEY)],
                &["$(id)", KEY, ROW],
            ),
            (
                "cli-plugin-channel-config-invalid",
                &[("alias", ALIAS), ("error", ERROR)],
                &[BINDING, ERROR],
            ),
            (
                "cli-plugin-channel-retained-row",
                &[("alias", ALIAS), ("key", KEY)],
                &[BINDING, KEY, ROW],
            ),
            (
                "cli-plugin-channel-retained-values",
                &[("alias", ALIAS), ("key", KEY)],
                &[BINDING, KEY, ROW, "`config`"],
            ),
            (
                "cli-plugin-channel-config-valid",
                &[("alias", ALIAS)],
                &[BINDING],
            ),
            (
                "cli-plugin-channel-activation-ready",
                &[("alias", ALIAS)],
                &[BINDING],
            ),
            (
                "cli-plugin-channel-activation-plugins-disabled",
                &[("alias", ALIAS), ("command", COMMAND)],
                &[BINDING, "plugins.enabled", COMMAND],
            ),
            (
                "cli-plugin-channel-activation-binding-disabled",
                &[("alias", ALIAS), ("command", COMMAND)],
                &[BINDING, COMMAND],
            ),
            (
                "cli-plugin-channel-activation-binding-disabled-manual",
                &[("alias", "a.b"), ("table", "[channels.plugin.\"a.b\"]")],
                &[
                    "plugin.a.b",
                    "[channels.plugin.\"a.b\"]",
                    "`enabled = true`",
                    "`config set`",
                ],
            ),
            (
                "cli-plugin-channel-activation-no-owner",
                &[("alias", ALIAS)],
                &[BINDING, "`channels`", "agents.<agent>.channels"],
            ),
            (
                "cli-plugin-channel-activation-over-ceiling",
                &[("alias", ALIAS)],
                &[BINDING, "plugins.max_active_instances"],
            ),
            (
                "cli-plugin-channel-activation-package-missing",
                &[("alias", ALIAS), ("name", PACKAGE)],
                &[BINDING, PACKAGE],
            ),
            (
                "cli-plugin-channel-activation-not-a-channel",
                &[("alias", ALIAS), ("name", PACKAGE)],
                &[BINDING, PACKAGE],
            ),
            (
                "cli-plugin-channel-activation-plan-failed",
                &[("alias", ALIAS), ("error", ERROR)],
                &[BINDING, ERROR],
            ),
            (
                "cli-plugin-channel-restart-note",
                &[("alias", ALIAS)],
                &[BINDING],
            ),
            (
                "cli-plugin-channel-bind-hint",
                &[("name", PACKAGE), ("command", COMMAND)],
                &[PACKAGE, PLACEHOLDER, COMMAND],
            ),
            (
                "cli-plugin-channel-bind-hint-egress",
                &[("name", PACKAGE), ("hosts", HOSTS)],
                &[
                    PACKAGE,
                    HOSTS,
                    PLACEHOLDER,
                    "`--egress declared`",
                    "`--egress none`",
                ],
            ),
        ];

        let english_source = include_str!("../locales/en/cli.ftl");
        for (key, args, expected_parts) in cases {
            let english = format_ftl_message(english_source, "en", key, args)
                .unwrap_or_else(|| panic!("{key} should format in en"));
            assert!(
                !english.trim().is_empty(),
                "{key} must not be empty in en; got {english:?}"
            );

            for (source, locale) in [
                (include_str!("../locales/en/cli.ftl"), "en"),
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
                // The decision commands print `--egress none` first, so a
                // block pasted whole fails closed, and the line introducing
                // them names the flags in that order.
                if matches!(
                    key,
                    "cli-plugin-channel-row-missing-declared"
                        | "cli-plugin-channel-bind-hint-egress"
                ) {
                    assert!(
                        value.find("`--egress none`") < value.find("`--egress declared`"),
                        "{key} in {locale} should name `--egress none` first; got: {value:?}"
                    );
                }
                // The removal line names the binding on its own, not only
                // inside the table it says to delete.
                if key == "cli-plugin-removed-binding-kept" {
                    assert!(
                        value.replace(TABLE, "").contains(BINDING),
                        "{key} in {locale} should name {BINDING:?} outside {TABLE:?}; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(
                        value, english,
                        "{key} in {locale} is the English string verbatim, so that catalogue was never translated"
                    );
                }
            }
        }
    }

    /// The `plugin info` / `plugin list --verify` load verdicts.
    ///
    /// These strings are the answer to "why does my plugin not show up", so a
    /// catalogue that omits one ships the raw `{key}` sentinel in its place, and
    /// a catalogue that copies English ships an untranslated answer. Both fail
    /// here. Every case also pins the interpolations that must survive
    /// translation: the plugin's identity, and the wasmtime cause chain that
    /// carries the WIT-drift rebuild hint.
    #[test]
    fn plugin_load_verdict_cli_strings_are_translated_in_every_locale() {
        const NAME: &str = "tool-fixture";
        const VERSION: &str = "0.0.0";
        const DESCRIPTION: &str = "a tool";
        const ERROR: &str = "failed to instantiate: type mismatch (hint: rebuild against wit/v0)";
        const CONFIG_ERROR: &str = "invalid plugin config: plugin 'tool-fixture' has configured values but declares no config_schema";
        const KEY: &str = "zpi1_WyJ0b29sLWZpeHR1cmUiLCJ0b29sIiwidG9vbC1maXh0dXJlIl0";

        let row = [
            ("name", NAME),
            ("version", VERSION),
            ("description", DESCRIPTION),
        ];
        let failed_row = [
            ("name", NAME),
            ("version", VERSION),
            ("description", DESCRIPTION),
            ("error", ERROR),
        ];
        /// One parity case: the Fluent key, its arguments, and the substrings
        /// every locale's rendering must contain.
        type ParityCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);
        let cases: [ParityCase; 13] = [
            (
                "cli-plugin-list-entry-loads",
                &row,
                &[NAME, VERSION, DESCRIPTION],
            ),
            (
                "cli-plugin-list-entry-failed",
                &failed_row,
                &[NAME, VERSION, DESCRIPTION, ERROR],
            ),
            (
                "cli-plugin-list-entry-signature-refused",
                &failed_row,
                &[NAME, VERSION, DESCRIPTION, ERROR],
            ),
            (
                "cli-plugin-info-signature-refused",
                &[("name", NAME), ("version", VERSION)],
                &[NAME, VERSION],
            ),
            (
                "cli-plugin-info-signature-refused-reason",
                &[("reason", ERROR)],
                &["signature_mode = strict", ERROR],
            ),
            (
                "cli-plugin-info-signature-refused-exit",
                &[("name", NAME)],
                &[NAME],
            ),
            (
                "cli-plugin-list-entry-no-component",
                &row,
                &[NAME, VERSION, DESCRIPTION],
            ),
            ("cli-plugin-info-load-ok", &[], &["WIT"]),
            ("cli-plugin-info-load-failed", &[("error", ERROR)], &[ERROR]),
            (
                "cli-plugin-info-load-config-refused",
                &[("error", CONFIG_ERROR), ("key", KEY)],
                &["WIT", CONFIG_ERROR, KEY, "config_schema"],
            ),
            ("cli-plugin-info-load-not-applicable", &[], &[]),
            (
                "cli-plugin-info-load-signature-refused",
                &[("error", ERROR)],
                &[ERROR],
            ),
            (
                "cli-plugin-info-load-failed-exit",
                &[("name", NAME)],
                &[NAME],
            ),
        ];

        let english_source = include_str!("../locales/en/cli.ftl");
        for (key, args, expected_parts) in cases {
            let english = format_ftl_message(english_source, "en", key, args)
                .unwrap_or_else(|| panic!("{key} should format in en"));
            assert!(
                !english.trim().is_empty(),
                "{key} must not be empty in en; got {english:?}"
            );

            for (source, locale) in [
                (include_str!("../locales/en/cli.ftl"), "en"),
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(
                        value, english,
                        "{key} in {locale} is the English string verbatim, so that catalogue was never translated"
                    );
                }
            }
        }
    }

    /// `zeroclaw estop` refuses to run because nothing enforces it, so every
    /// catalogue must say so in its own language, name the command in the
    /// refusal, and carry the `--help` and status wording that matches it. A
    /// catalogue that copies English fails as untranslated.
    #[test]
    fn cron_session_target_descriptions_are_translated_in_every_locale() {
        let english_source = include_str!("../locales/en/cli.ftl");
        for key in [
            "tool-cron-add-param-session-target",
            "tool-cron-update-param-session-target",
        ] {
            let english = format_ftl_message(english_source, "en", key, &[])
                .unwrap_or_else(|| panic!("{key} should format in en"));
            for (source, locale) in [
                (include_str!("../locales/en/cli.ftl"), "en"),
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, &[])
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                // The two values are wire names the model must send as written.
                for wire in ["'isolated'", "'main'"] {
                    assert!(
                        value.contains(wire),
                        "{key} in {locale} should keep {wire}; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(value, english, "{key} should be translated in {locale}");
                }
            }
        }
    }

    #[test]
    fn estop_not_enforced_strings_are_translated_in_every_locale() {
        let cases: [(&str, &[(&str, &str)]); 5] = [
            ("cli-estop-not-enforced", &[]),
            ("cli-estop-about", &[]),
            ("cli-estop-status-about", &[]),
            ("cli-estop-resume-about", &[]),
            ("cli-status-estop", &[("v", "true")]),
        ];

        // The phrase each locale uses to say the command is not enforced.
        // Without it a catalogue could go back to describing `estop` as
        // engaging or resuming a stop and still be a translated string.
        let not_enforced = |locale: &str, key: &str| -> &'static str {
            match (locale, key) {
                ("en", _) => "not enforced",
                ("es", _) => "no se hace cumplir",
                ("fr", "cli-estop-not-enforced") => "pas appliqué",
                ("fr", _) => "non appliqué",
                ("ja", "cli-estop-not-enforced") => "適用されていません",
                ("ja", _) => "未適用",
                ("zh-CN", _) => "未生效",
                _ => unreachable!("unexpected locale {locale}"),
            }
        };

        let english_source = include_str!("../locales/en/cli.ftl");
        for (key, args) in cases {
            let english = format_ftl_message(english_source, "en", key, args)
                .unwrap_or_else(|| panic!("{key} should format in en"));

            for (source, locale) in [
                (include_str!("../locales/en/cli.ftl"), "en"),
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                assert!(
                    !value.trim().is_empty(),
                    "{key} must not be empty in {locale}"
                );
                assert!(
                    value.to_lowercase().contains(not_enforced(locale, key)),
                    "{key} in {locale} should say the command is not enforced; got: {value:?}"
                );
                if key == "cli-estop-not-enforced" {
                    assert!(
                        value.contains("zeroclaw estop"),
                        "{key} in {locale} should name the command; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(
                        value, english,
                        "{key} in {locale} is the English string verbatim, so that catalogue was never translated"
                    );
                }
            }
        }
    }

    /// The install and remove refusals for something the host never admitted
    /// at a package name.
    ///
    /// The install refusal exists to hand the operator the recovery command,
    /// so every catalogue must carry the literal `zeroclaw plugin remove
    /// <name>` invocation with the package name inlined. The remove refusal
    /// must inline the host's reason verbatim, since it says why nothing was
    /// deleted. The messages for retained install, recovery and staging files,
    /// and for a changed namespace, must carry the retained path and the
    /// host's reason. A catalogue that copies English fails as untranslated.
    #[test]
    fn plugin_unadmitted_package_strings_are_translated_in_every_locale() {
        const REASON: &str =
            "plugin 'tool-fixture' is unsigned and signature verification is required";
        /// One parity case: the Fluent key, its arguments, and the substrings
        /// every locale's rendering must contain.
        type ParityCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);
        const PATH: &str = "/plugins/.tool-fixture.recovering-v1-0/package";
        let cases: [ParityCase; 8] = [
            (
                "cli-plugin-install-unadmitted-package",
                &[("name", "tool-fixture")],
                &["`zeroclaw plugin remove tool-fixture`"],
            ),
            (
                "cli-plugin-remove-unadmitted-package",
                &[("name", "tool-fixture"), ("reason", REASON)],
                &["`zeroclaw plugin remove`", "'tool-fixture'", REASON],
            ),
            (
                "cli-plugin-install-retained",
                &[("path", PATH), ("reason", REASON)],
                &[PATH, REASON],
            ),
            (
                "cli-plugin-install-move-unsupported",
                &[("reason", REASON)],
                &[REASON, "FreeBSD", "NFS", "3.15"],
            ),
            (
                "cli-plugin-install-move-unsupported-cleanup",
                &[("path", PATH), ("reason", REASON)],
                &[PATH, REASON],
            ),
            (
                "cli-plugin-recovery-retained",
                &[("path", PATH), ("reason", REASON)],
                &[PATH, REASON, "plugin remove"],
            ),
            ("cli-plugin-staging-retained", &[("path", PATH)], &[PATH]),
            (
                "cli-plugin-namespace-changed",
                &[("reason", REASON)],
                &[REASON],
            ),
        ];

        for (key, args, expected_parts) in cases {
            let english =
                format_ftl_message(include_str!("../locales/en/cli.ftl"), "en", key, args)
                    .unwrap_or_else(|| panic!("{key} should format in en"));
            for (source, locale) in [
                (include_str!("../locales/en/cli.ftl"), "en"),
                (include_str!("../locales/es/cli.ftl"), "es"),
                (include_str!("../locales/fr/cli.ftl"), "fr"),
                (include_str!("../locales/ja/cli.ftl"), "ja"),
                (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
            ] {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} must contain {expected:?}; got: {value:?}"
                    );
                }
                if locale != "en" {
                    assert_ne!(
                        value, english,
                        "{key} in {locale} is the English string verbatim, so that catalogue was never translated"
                    );
                }
            }
        }
    }

    #[test]
    fn channel_runtime_committed_cli_catalogs_format_from_fluent() {
        let cases = [
            ("channel-runtime-task-deadline", &[][..], [].as_slice()),
            (
                "channel-runtime-still-working",
                &[("seconds", "60")][..],
                ["60"].as_slice(),
            ),
            (
                "channel-runtime-malformed-tool-output",
                &[][..],
                [].as_slice(),
            ),
            ("channel-runtime-new-session", &[][..], [].as_slice()),
            ("channel-runtime-stop-sent", &[][..], [].as_slice()),
            ("channel-runtime-stop-no-task", &[][..], [].as_slice()),
            (
                "channel-runtime-stop-folded-followup",
                &[][..],
                [].as_slice(),
            ),
            (
                "channel-runtime-model-empty",
                &[][..],
                ["/model <model-id>"].as_slice(),
            ),
            (
                "channel-runtime-model-switched",
                &[("model", "gpt-test"), ("provider", "openai.default")][..],
                ["gpt-test", "openai.default"].as_slice(),
            ),
            (
                "channel-runtime-agent-scope-rejected",
                &[
                    ("sender", "zeroclaw_user"),
                    ("agent", "agent-alpha"),
                    ("model", "gpt-test"),
                ][..],
                [
                    "zeroclaw_user",
                    "agent-alpha",
                    "/model --agent",
                    "/model --user gpt-test",
                    "admin_for_agent_scope",
                    "true",
                ]
                .as_slice(),
            ),
            (
                "channel-runtime-no-reply-refused",
                &[][..],
                ["🚫"].as_slice(),
            ),
            (
                "channel-runtime-no-reply-failed",
                &[][..],
                ["⚠️"].as_slice(),
            ),
            (
                "channel-runtime-current-model-status",
                &[("provider", "openai.default"), ("model", "gpt-test")][..],
                ["openai.default", "gpt-test"].as_slice(),
            ),
            (
                "channel-runtime-model-switch-hint",
                &[][..],
                ["/model <model-id>", "/model <hint>"].as_slice(),
            ),
            (
                "channel-runtime-provider-switch-hint",
                &[][..],
                ["/models <model_provider>"].as_slice(),
            ),
            (
                "channel-runtime-available-providers-header",
                &[][..],
                ["model_provider"].as_slice(),
            ),
            (
                "channel-runtime-configured-routes-header",
                &[][..],
                [].as_slice(),
            ),
            (
                "channel-runtime-no-cached-models",
                &[("provider", "openai.default")][..],
                [
                    "openai.default",
                    "zeroclaw models refresh --model-provider openai.default",
                ]
                .as_slice(),
            ),
            (
                "channel-runtime-cached-model-ids-header",
                &[("count", "7")][..],
                ["7"].as_slice(),
            ),
            (
                "channel-runtime-config-switch-hints",
                &[][..],
                ["/models <model_provider>", "/model <model-id>"].as_slice(),
            ),
            (
                "channel-runtime-config-block-title",
                &[("provider", "openai.default"), ("model", "gpt-test")][..],
                ["openai.default", "gpt-test"].as_slice(),
            ),
            (
                "channel-runtime-config-select-provider-placeholder",
                &[][..],
                ["model_provider"].as_slice(),
            ),
            (
                "channel-runtime-config-select-model-placeholder",
                &[][..],
                [].as_slice(),
            ),
            (
                "channel-runtime-config-provider-label",
                &[][..],
                ["ModelProvider"].as_slice(),
            ),
            (
                "channel-runtime-config-model-label",
                &[][..],
                ["*"].as_slice(),
            ),
            ("channel-runtime-scope-user", &[][..], [].as_slice()),
            ("channel-runtime-scope-agent", &[][..], [].as_slice()),
            (
                "channel-runtime-scope-overrides-summary",
                &[
                    ("user", "`openai.default` / `gpt-user`"),
                    ("agent", "—"),
                    ("session", "`openai.default` / `gpt-session`"),
                    ("default", "`openai.default` / `gpt-default`"),
                ][..],
                [
                    "`openai.default` / `gpt-user`",
                    "`openai.default` / `gpt-session`",
                    "`openai.default` / `gpt-default`",
                    "/model --user|--agent <model-id>",
                ]
                .as_slice(),
            ),
            (
                "channel-runtime-set-provider-switched",
                &[("provider", "openai.default"), ("model", "gpt-test")][..],
                ["openai.default", "gpt-test", "/model <model-id>"].as_slice(),
            ),
            (
                "channel-runtime-set-provider-init-failed",
                &[("provider", "openai.default"), ("error", "bad key")][..],
                ["openai.default", "bad key"].as_slice(),
            ),
            (
                "channel-runtime-provider-ambiguous",
                &[("family", "openai"), ("list", "`openai.default`")][..],
                ["openai", "`openai.default`", "/models openai.<alias>"].as_slice(),
            ),
            (
                "channel-runtime-provider-no-alias",
                &[("provider", "openai.default")][..],
                [
                    "openai.default",
                    "[providers.models.openai.default]",
                    "api_key/uri",
                    "/models",
                ]
                .as_slice(),
            ),
            (
                "channel-runtime-provider-unknown",
                &[("provider", "openai.default")][..],
                ["openai.default", "/models"].as_slice(),
            ),
            (
                "channel-runtime-scoped-model-empty",
                &[][..],
                ["/model --user|--agent <model-id>"].as_slice(),
            ),
            (
                "channel-runtime-scoped-model-switched",
                &[
                    ("model", "gpt-test"),
                    ("provider", "openai.default"),
                    ("scope", "user"),
                ][..],
                ["gpt-test", "openai.default", "user"].as_slice(),
            ),
            (
                "channel-runtime-shadow-note",
                &[("model", "gpt-test"), ("provider", "openai.default")][..],
                ["gpt-test", "openai.default", "/model"].as_slice(),
            ),
            (
                "channel-runtime-thinking-set",
                &[("level", "high")][..],
                ["high", "/thinking reset"].as_slice(),
            ),
            (
                "channel-runtime-thinking-cleared",
                &[("default", "medium")][..],
                ["medium"].as_slice(),
            ),
            (
                "channel-runtime-thinking-default",
                &[("default", "medium")][..],
                ["medium", "/thinking high", "/thinking max", "/thinking off"].as_slice(),
            ),
            (
                "channel-runtime-thinking-invalid",
                &[("raw", "banana")][..],
                [
                    "banana",
                    "/thinking off|minimal|low|medium|high|max",
                    "/thinking on",
                    "/thinking reset",
                ]
                .as_slice(),
            ),
            (
                "channel-runtime-provider-turn-init-failed",
                &[("provider", "openai.default"), ("error", "bad key")][..],
                ["openai.default", "bad key", "/models"].as_slice(),
            ),
            ("channel-runtime-effort-routing-invalid", &[][..], &[][..]),
            (
                "channel-runtime-fallback-footer",
                &[
                    ("requested", "openai.default"),
                    ("actual", "anthropic.default"),
                    ("model", "claude-test"),
                ][..],
                [
                    "openai.default",
                    "anthropic.default",
                    "claude-test",
                    "/models",
                ]
                .as_slice(),
            ),
        ];

        for (source, locale) in [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ] {
            for (key, args, expected_parts) in cases {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn skills_install_cli_strings_format_from_fluent() {
        type FormatCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str]);

        let en_cases: &[FormatCase<'_>] = &[
            (
                "cli-skills-install-start",
                &[("source", "example-skill")][..],
                &["Installing skill from", "example-skill"],
            ),
            (
                "cli-skills-install-resolving-registry",
                &[("source", "example-skill")][..],
                &["  Resolving", "example-skill", "skills registry"],
            ),
            (
                "cli-skills-install-installed-audited",
                &[("status", "OK"), ("path", "/tmp/example"), ("files", "3")][..],
                &["  OK", "/tmp/example", "3 files scanned"],
            ),
            (
                "cli-skills-install-security-audit-completed",
                &[][..],
                &["  Security audit completed successfully"],
            ),
            (
                "cli-skills-install-tier-official",
                &[("name", "example-skill"), ("version", "1.2.3")][..],
                &["example-skill", "1.2.3", "Official"],
            ),
            (
                "cli-skills-install-tier-community",
                &[("name", "example-skill"), ("version", "1.2.3")][..],
                &[
                    "example-skill",
                    "1.2.3",
                    "Community submission",
                    "zeroclaw skills audit example-skill",
                ],
            ),
        ];
        let zh_cn_cases: &[FormatCase<'_>] = &[
            (
                "cli-skills-install-start",
                &[("source", "example-skill")][..],
                &["正在安装技能来源", "example-skill"],
            ),
            (
                "cli-skills-install-resolving-registry",
                &[("source", "example-skill")][..],
                &["  正在从技能注册表解析", "example-skill"],
            ),
            (
                "cli-skills-install-installed-audited",
                &[("status", "OK"), ("path", "/tmp/example"), ("files", "3")][..],
                &["  OK", "/tmp/example", "已扫描 3 个文件"],
            ),
            (
                "cli-skills-install-security-audit-completed",
                &[][..],
                &["  安全审计已成功完成"],
            ),
            (
                "cli-skills-install-tier-official",
                &[("name", "example-skill"), ("version", "1.2.3")][..],
                &["example-skill", "1.2.3", "官方"],
            ),
            (
                "cli-skills-install-tier-community",
                &[("name", "example-skill"), ("version", "1.2.3")][..],
                &[
                    "example-skill",
                    "1.2.3",
                    "社区提交",
                    "zeroclaw skills audit example-skill",
                ],
            ),
        ];

        for (source, locale, cases) in [
            (include_str!("../locales/en/cli.ftl"), "en", en_cases),
            (
                include_str!("../locales/zh-CN/cli.ftl"),
                "zh-CN",
                zh_cn_cases,
            ),
        ] {
            for (key, args, expected_parts) in cases {
                let value = format_ftl_message(source, locale, key, args)
                    .unwrap_or_else(|| panic!("{key} should format in {locale}"));
                for expected in *expected_parts {
                    assert!(
                        value.contains(expected),
                        "{key} in {locale} should preserve {expected:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn daemon_gateway_bind_cli_strings_format_from_fluent() {
        // The daemon gateway-bind pre-flight messagesare routed through
        // Fluent from src/main.rs via `ta(...)`. Guard the key names and their
        // `{$host}`/`{$port}` placeholders so a typo can't silently degrade the
        // operator-facing fail-fast message back to a `{cli-...}` stub.
        let en = include_str!("../locales/en/cli.ftl");
        let args = &[("host", "127.0.0.1"), ("port", "9090")][..];

        let already_running =
            format_ftl_message(en, "en", "cli-daemon-gateway-already-running", args)
                .expect("cli-daemon-gateway-already-running should format");
        assert!(already_running.contains("127.0.0.1:9090"));
        assert!(already_running.contains("ZeroClaw gateway is already running"));
        assert!(already_running.contains("gateway.port"));

        let port_occupied = format_ftl_message(en, "en", "cli-daemon-gateway-port-occupied", args)
            .expect("cli-daemon-gateway-port-occupied should format");
        assert!(port_occupied.contains("127.0.0.1:9090"));
        assert!(port_occupied.contains("already in use by another process"));
        assert!(port_occupied.contains("gateway.port"));
    }

    #[test]
    fn normalize_locale_strips_encoding() {
        assert_eq!(normalize_locale("en_US.UTF-8"), "en");
        assert_eq!(normalize_locale("fr"), "fr");
    }

    #[test]
    fn normalize_locale_falls_back_from_region_to_language_catalogue() {
        assert_eq!(normalize_locale("fr_FR.UTF-8"), "fr");
        assert_eq!(normalize_locale("es_AR.UTF-8"), "es");
        assert_eq!(normalize_locale("ja_JP.eucJP"), "ja");
        assert_eq!(normalize_locale("fr_FR@euro"), "fr");
        assert_eq!(normalize_locale("es-MX"), "es");
        // A region with its own catalogue keeps it, in its registry spelling.
        assert_eq!(normalize_locale("zh_cn.utf8"), "zh-CN");
        // No catalogue for the language either: left as is (English is used).
        assert_eq!(normalize_locale("zh_TW.UTF-8"), "zh-TW");
        assert_eq!(normalize_locale("de_DE.UTF-8"), "de-DE");
        assert_eq!(normalize_locale("zh_CN.utf8"), "zh-CN");
        assert_eq!(normalize_locale("fr"), "fr");
    }

    #[test]
    fn normalized_env_locale_rejects_posix_sentinels() {
        assert_eq!(normalized_env_locale(""), None);
        assert_eq!(normalized_env_locale("   "), None);
        assert_eq!(normalized_env_locale("C"), None);
        assert_eq!(normalized_env_locale("c"), None);
        assert_eq!(normalized_env_locale("POSIX"), None);
        assert_eq!(normalized_env_locale("posix"), None);
    }

    #[test]
    fn normalized_env_locale_normalizes_posix_format() {
        assert_eq!(
            normalized_env_locale("zh_CN.UTF-8"),
            Some("zh-CN".to_string())
        );
        assert_eq!(normalized_env_locale("fr_FR"), Some("fr".to_string()));
        assert_eq!(normalized_env_locale(" ja "), Some("ja".to_string()));
    }

    #[test]
    fn pick_locale_skips_posix_sentinel_to_find_a_usable_candidate() {
        // LC_ALL=C with LANG=zh_CN.UTF-8 is common in CI/containers: sys-locale
        // yields "C" as the top-priority candidate, but it must not shadow
        // the real locale carried by a lower-priority variable.
        let candidates = ["C".to_string(), "zh-CN".to_string()];
        assert_eq!(
            pick_locale(candidates.into_iter()),
            Some("zh-CN".to_string())
        );
    }

    #[test]
    fn pick_locale_returns_none_when_all_candidates_are_sentinels() {
        let candidates = ["C".to_string(), "POSIX".to_string(), "".to_string()];
        assert_eq!(pick_locale(candidates.into_iter()), None);
    }

    #[test]
    fn detect_locale_defaults_to_en_without_config() {
        // Locale is config-only. read_config_table() is pure parsing over a
        // string; verify the fallback contract without touching the real
        // filesystem or env. An absent/locale-less table must yield "en".
        assert_eq!(locale_from_table(None), None);
        let no_locale: toml::Table = "model = \"x\"".parse().unwrap();
        assert_eq!(locale_from_table(Some(no_locale)), None);
        let empty_locale: toml::Table = "locale = \"\"".parse().unwrap();
        assert_eq!(locale_from_table(Some(empty_locale)), None);
        // detect_locale layers the "en" fallback over locale_from_table.
        assert_eq!(
            locale_from_table(None).unwrap_or_else(|| "en".to_string()),
            "en"
        );
    }

    #[test]
    fn load_ftl_from_disk_reads_config_dir_data_ftl() {
        // Verify the loader resolves a locale's FTL path and returns the
        // reader's content — using an in-memory reader so no real filesystem
        // or environment is touched. The path must carry the locale and
        // filename so a fetched catalogue at <dir>/.../<locale>/<file> is found.
        let seen = std::cell::RefCell::new(Vec::<std::path::PathBuf>::new());
        let loaded = load_ftl_with_reader("xx", "cli.ftl", |p| {
            seen.borrow_mut().push(p.to_path_buf());
            Some("cli-probe = hit\n".to_string())
        });
        assert_eq!(loaded.as_deref(), Some("cli-probe = hit\n"));

        let paths = seen.borrow();
        assert!(!paths.is_empty(), "reader must be consulted with a path");
        let p = paths[0].to_string_lossy();
        assert!(p.contains("xx"), "path must carry the locale: {p}");
        assert!(p.ends_with("cli.ftl"), "path must target the file: {p}");
    }

    #[test]
    fn non_english_locales_format_context_window_args() {
        for locale in ["es", "fr", "ja", "zh-CN"] {
            let sources = load_cli_ftl_sources(locale);

            for (key, args) in [
                (
                    "cli-doctor-ctxwin-set",
                    vec![("provider_ref", "groq.test"), ("ctx", "131072")],
                ),
                (
                    "cli-doctor-ctxwin-would-set",
                    vec![("provider_ref", "groq.test"), ("ctx", "131072")],
                ),
                (
                    "cli-doctor-ctxwin-already-set",
                    vec![("provider_ref", "groq.test"), ("ctx", "131072")],
                ),
                (
                    "cli-doctor-ctxwin-not-found",
                    vec![("provider_ref", "groq.test")],
                ),
                (
                    "cli-doctor-ctxwin-fetch-failed",
                    vec![("provider_ref", "groq.test")],
                ),
            ] {
                let formatted = format_cli_string_with_args(&sources, key, &args)
                    .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(
                    formatted.contains("groq.test"),
                    "{locale}: {key} missing provider_ref in: {formatted}"
                );
                if args.iter().any(|(k, _)| *k == "ctx") {
                    assert!(
                        formatted.contains("131072"),
                        "{locale}: {key} missing ctx value in: {formatted}"
                    );
                }
                assert!(
                    !formatted.contains("{provider_ref}"),
                    "{locale}: {key} has unformatted placeholder in: {formatted}"
                );
                assert!(
                    !formatted.contains("{ctx}"),
                    "{locale}: {key} has unformatted placeholder in: {formatted}"
                );
            }

            // Test the new update-context-windows about key (no args)
            let about_formatted = format_cli_string_with_args(
                &sources,
                "cli-doctor-update-context-windows-about",
                &[],
            )
            .unwrap_or_else(|| {
                panic!("{locale}: cli-doctor-update-context-windows-about should format")
            });
            assert!(
                !about_formatted.is_empty(),
                "{locale}: cli-doctor-update-context-windows-about should not be empty"
            );
            if locale == "zh-CN" {
                assert!(
                    about_formatted.contains("提供"),
                    "{locale}: cli-doctor-update-context-windows-about should have Chinese text, got: {about_formatted}"
                );
            }

            let bar_formatted = format_cli_string_with_args(
                &sources,
                "cli-agent-context-bar",
                &[
                    ("used", "1000"),
                    ("max", "8192"),
                    ("bar", "██░░"),
                    ("pct", "12"),
                ],
            )
            .unwrap_or_else(|| panic!("{locale}: cli-agent-context-bar should format"));
            assert!(
                bar_formatted.contains("1000"),
                "{locale}: cli-agent-context-bar missing used value in: {bar_formatted}"
            );
            assert!(
                bar_formatted.contains("8192"),
                "{locale}: cli-agent-context-bar missing max value in: {bar_formatted}"
            );
            assert!(
                !bar_formatted.contains("{used}"),
                "{locale}: cli-agent-context-bar has unformatted placeholder in: {bar_formatted}"
            );
            assert!(
                !bar_formatted.contains("{max}"),
                "{locale}: cli-agent-context-bar has unformatted placeholder in: {bar_formatted}"
            );
            assert!(
                !bar_formatted.contains("{bar}"),
                "{locale}: cli-agent-context-bar has unformatted placeholder in: {bar_formatted}"
            );
            assert!(
                !bar_formatted.contains("{pct}"),
                "{locale}: cli-agent-context-bar has unformatted placeholder in: {bar_formatted}"
            );
        }
    }

    #[test]
    fn budget_refusal_strings_format_in_every_locale() {
        // Both fail-closed budget refusals are user-facing in every committed
        // locale: the floor refusal interpolates its measured numbers and the
        // unconfigured-window refusal names the max_context_tokens remediation.
        for (source, locale) in committed_locale_sources() {
            for (key, args) in [
                (
                    "turn-system-floor-exceeds-budget-error",
                    vec![("floor", "143448"), ("budget", "40000")],
                ),
                ("turn-context-window-unconfigured-error", vec![]),
            ] {
                let formatted = format_ftl_message(source, locale, key, &args)
                    .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(!formatted.is_empty(), "{locale}: {key} should not be empty");
                for (name, value) in args {
                    assert!(
                        formatted.contains(value),
                        "{locale}: {key} missing {name} in: {formatted}"
                    );
                    assert!(
                        !formatted.contains(&format!("{{${name}}}")),
                        "{locale}: {key} has unformatted placeholder in: {formatted}"
                    );
                }
            }
        }
    }

    #[test]
    fn integration_info_chrome_strings_format_in_all_locales() {
        let argless_keys = [
            "cli-integrations-category-heading",
            "cli-integrations-category-chat",
            "cli-integrations-category-ai-model",
            "cli-integrations-category-tools-automation",
            "cli-integrations-category-platform",
            "cli-integrations-status-heading",
            "cli-integrations-status-active",
            "cli-integrations-status-available",
            "cli-integrations-setup-heading",
            "cli-integrations-setup-macos-heading",
            "cli-integrations-builtin-heading",
            "cli-integrations-chat-bind",
            "cli-integrations-chat-enable",
            "cli-integrations-chat-imessage-transport",
            "cli-integrations-chat-imessage-permissions",
        ];
        let args = [
            ("name", "definitely-not-a-real-integration"),
            ("quickstart", "`zeroclaw quickstart`"),
            (
                "channel_config",
                "`zeroclaw config set channels.<name>.<field>=<value>`",
            ),
        ];

        for (source, locale) in committed_locale_sources() {
            for key in argless_keys {
                let formatted = format_ftl_message(source, locale, key, &[])
                    .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(!formatted.is_empty(), "{locale}: {key} should not be empty");
                assert!(
                    !formatted.contains('{') && !formatted.contains('}'),
                    "{locale}: {key} left an unformatted placeholder: {formatted}"
                );
            }

            for (key, setup_args) in [
                (
                    "cli-integrations-chat-telegram-prepare",
                    vec![("botfather", "@BotFather"), ("channel", "Telegram")],
                ),
                (
                    "cli-integrations-chat-discord-prepare",
                    vec![
                        ("url", "https://discord.com/developers/applications"),
                        ("intent", "MESSAGE CONTENT"),
                    ],
                ),
                (
                    "cli-integrations-chat-slack-prepare",
                    vec![("url", "https://api.slack.com/apps")],
                ),
                (
                    "cli-integrations-chat-configure",
                    vec![("command", "zerocode"), ("channel", "Telegram")],
                ),
                (
                    "cli-integrations-chat-generic-setup",
                    vec![("command", "zerocode"), ("channel", "MQTT")],
                ),
            ] {
                let formatted = format_ftl_message(source, locale, key, &setup_args)
                    .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                for (_, protected) in setup_args {
                    assert!(
                        formatted.contains(protected),
                        "{locale}: {key} must preserve {protected:?}: {formatted}"
                    );
                }
                assert!(
                    !formatted.contains('{') && !formatted.contains('}'),
                    "{locale}: {key} left an unformatted placeholder: {formatted}"
                );
            }

            let enable = format_ftl_message(source, locale, "cli-integrations-chat-enable", &[])
                .expect("channel activation guidance should format");
            let expected = match locale {
                "en" => "only after reviewing",
                "es" => "solo después de revisar",
                "fr" => "uniquement après avoir vérifié",
                "ja" => "確認してから",
                "zh-CN" => "确认设置和访问权限后",
                _ => unreachable!("unlisted committed locale: {locale}"),
            };
            assert!(enable.contains(expected), "{locale}: {enable}");

            let imessage_transport = format_ftl_message(
                source,
                locale,
                "cli-integrations-chat-imessage-transport",
                &[],
            )
            .expect("iMessage transport guidance should format");
            let expected_transport = match locale {
                "en" => "AppleScript automation",
                "es" => "automatización de AppleScript",
                "fr" => "automatisation AppleScript",
                "ja" => "AppleScript オートメーション",
                "zh-CN" => "AppleScript 自动化",
                _ => unreachable!("unlisted committed locale: {locale}"),
            };
            assert!(
                imessage_transport.contains(expected_transport),
                "{locale}: {imessage_transport}"
            );

            let imessage_permissions = format_ftl_message(
                source,
                locale,
                "cli-integrations-chat-imessage-permissions",
                &[],
            )
            .expect("iMessage permission guidance should format");
            let expected_permission = match locale {
                "en" => "Full Disk Access",
                "es" => "Acceso total al disco",
                "fr" => "accès complet au disque",
                "ja" => "フルディスクアクセス",
                "zh-CN" => "完全磁盘访问权限",
                _ => unreachable!("unlisted committed locale: {locale}"),
            };
            assert!(
                imessage_permissions.contains(expected_permission),
                "{locale}: {imessage_permissions}"
            );

            let unknown = format_ftl_message(source, locale, "cli-integrations-unknown", &args)
                .unwrap_or_else(|| panic!("{locale}: cli-integrations-unknown should format"));
            for protected in [
                "definitely-not-a-real-integration",
                "`zeroclaw quickstart`",
                "`zeroclaw config set channels.<name>.<field>=<value>`",
            ] {
                assert!(
                    unknown.contains(protected),
                    "{locale}: cli-integrations-unknown must preserve {protected:?}: {unknown}"
                );
            }
            assert!(
                !unknown.contains('{') && !unknown.contains('}'),
                "{locale}: cli-integrations-unknown left an unformatted placeholder: {unknown}"
            );

            match locale {
                "es" => assert!(unknown.contains("Integración desconocida")),
                "fr" => assert!(unknown.contains("Intégration inconnue")),
                "ja" => assert!(unknown.contains("不明なインテグレーション")),
                "zh-CN" => assert!(unknown.contains("未知的集成")),
                "en" => assert!(unknown.contains("Unknown integration")),
                _ => unreachable!("unlisted committed locale: {locale}"),
            }
        }
    }

    #[test]
    fn provider_terminal_failure_endpoint_messages_are_owned_by_each_locale() {
        for locale in ["en", "es", "fr", "ja", "zh-CN"] {
            let sources = load_cli_ftl_sources(locale);
            for key in [
                "cli-agent-error-provider-connection-local",
                "cli-agent-error-provider-connection-remote",
            ] {
                let formatted = format_cli_string_with_args(
                    &sources,
                    key,
                    &[("endpoint", "http://127.0.0.1:11434/v1")],
                )
                .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(
                    formatted.contains("http://127.0.0.1:11434/v1"),
                    "{locale}: {key} must own endpoint grammar: {formatted}"
                );
                assert!(
                    !formatted.contains("{$endpoint}"),
                    "{locale}: {key} left an unformatted placeholder: {formatted}"
                );
            }
        }
    }

    #[test]
    fn provider_credential_messages_are_owned_by_each_locale() {
        for (source, locale) in committed_locale_sources() {
            let missing = format_ftl_message(
                source,
                locale,
                "cli-agent-error-provider-credentials-missing",
                &[],
            )
            .unwrap_or_else(|| panic!("{locale}: missing-credentials message should format"));
            assert!(!missing.is_empty(), "{locale}: missing-credentials message");

            for key in [
                "cli-agent-error-provider-credentials-missing-named",
                "cli-agent-error-provider-authentication-named",
            ] {
                let formatted =
                    format_ftl_message(source, locale, key, &[("provider", "custom.test")])
                        .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(
                    formatted.contains("custom.test"),
                    "{locale}: {key} must include the configured provider: {formatted}"
                );
                assert!(
                    !formatted.contains("{$provider}"),
                    "{locale}: {key} left an unformatted placeholder: {formatted}"
                );
            }
        }
    }

    #[test]
    fn terminal_completion_messages_are_owned_by_each_locale() {
        for (source, locale) in committed_locale_sources() {
            for key in [
                "cli-agent-error-invalid-semantic-completion",
                "cli-agent-error-incomplete-after-provider-tools",
            ] {
                let formatted = format_ftl_message(source, locale, key, &[])
                    .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(!formatted.is_empty(), "{locale}: {key} should not be empty");
            }

            for key in [
                "cli-delegate-error-invalid-semantic-completion",
                "cli-delegate-error-incomplete-after-provider-tools",
            ] {
                let formatted =
                    format_ftl_message(source, locale, key, &[("agent_name", "delegate")])
                        .unwrap_or_else(|| panic!("{locale}: {key} should format"));
                assert!(
                    formatted.contains("delegate"),
                    "{locale}: {key} must include the agent name: {formatted}"
                );
                assert!(
                    !formatted.contains("{$agent_name}"),
                    "{locale}: {key} left an unformatted placeholder: {formatted}"
                );
            }
        }
    }

    /// Argless `channel-approval-*` keys must be defined and non-empty in
    /// every committed locale.
    const CHANNEL_APPROVAL_ARGLESS_KEYS: &[&str] = &[
        "channel-approval-heading",
        "channel-approval-heading-shout",
        "channel-approval-tool-label",
        "channel-approval-args-label",
        "channel-approval-btn-approve",
        "channel-approval-btn-deny",
        "channel-approval-btn-always",
        "channel-approval-tap-instruction",
        "channel-telegram-approval-ack-approved",
        "channel-telegram-approval-ack-always-approved",
        "channel-telegram-approval-ack-denied",
        "channel-telegram-approval-ack-not-accepted",
        "channel-telegram-approval-ack-unknown",
        "channel-discord-approval-btn-allow-once",
        "channel-discord-approval-btn-allow-session",
        "channel-discord-approval-btn-allow-always",
        "channel-approval-opt-allow-once",
        "channel-approval-opt-allow-always",
        "channel-approval-opt-reject",
        "channel-approval-opt-reject-with-edit",
    ];

    fn committed_locale_sources() -> [(&'static str, &'static str); 5] {
        [
            (include_str!("../locales/en/cli.ftl"), "en"),
            (include_str!("../locales/es/cli.ftl"), "es"),
            (include_str!("../locales/fr/cli.ftl"), "fr"),
            (include_str!("../locales/ja/cli.ftl"), "ja"),
            (include_str!("../locales/zh-CN/cli.ftl"), "zh-CN"),
        ]
    }

    #[test]
    fn channel_approval_keys_are_defined_in_every_locale() {
        // Key-parity + command-preservation guard: every new
        // `channel-approval-*` key must be defined in all 5 committed
        // locales, and the complete Rust-built reply commands — plus the
        // tool arg — must survive translation verbatim.
        for (source, locale) in committed_locale_sources() {
            for key in CHANNEL_APPROVAL_ARGLESS_KEYS {
                let value = format_ftl_message(source, locale, key, &[])
                    .unwrap_or_else(|| panic!("{locale}: {key} should be defined"));
                assert!(!value.is_empty(), "{locale}: {key} should not be empty");
            }

            let attribution = format_ftl_message(
                source,
                locale,
                "channel-approval-independent-delegate",
                &[("caller", "caller<&"), ("target", "target>")],
            )
            .unwrap_or_else(|| {
                panic!("{locale}: channel-approval-independent-delegate should be defined")
            });
            for alias in ["caller<&", "target>"] {
                assert!(
                    attribution.contains(alias),
                    "{locale}: attribution should preserve {alias:?}; got {attribution:?}"
                );
            }

            let title =
                format_ftl_message(source, locale, "channel-approval-title", &[("tool", "git")])
                    .unwrap_or_else(|| {
                        panic!("{locale}: channel-approval-title should be defined")
                    });
            assert!(
                title.contains("git"),
                "{locale}: channel-approval-title should inline the tool arg; got {title:?}"
            );

            let yesno = format_ftl_message(
                source,
                locale,
                "channel-approval-reply-instruction-yesno",
                &[
                    ("yes_command", "abc123 yes"),
                    ("no_command", "abc123 no"),
                    ("always_command", "abc123 always"),
                ],
            )
            .unwrap_or_else(|| {
                panic!("{locale}: channel-approval-reply-instruction-yesno should be defined")
            });
            for expected in ["abc123 yes", "abc123 no", "abc123 always"] {
                assert!(
                    yesno.contains(expected),
                    "{locale}: reply-instruction-yesno should preserve {expected:?} verbatim; got {yesno:?}"
                );
            }

            let approve_deny = format_ftl_message(
                source,
                locale,
                "channel-approval-reply-instruction-approve-deny",
                &[
                    ("approve_command", "abc123 approve"),
                    ("deny_command", "abc123 deny"),
                    ("always_command", "abc123 always"),
                ],
            )
            .unwrap_or_else(|| {
                panic!(
                    "{locale}: channel-approval-reply-instruction-approve-deny should be defined"
                )
            });
            for expected in ["abc123 approve", "abc123 deny", "abc123 always"] {
                assert!(
                    approve_deny.contains(expected),
                    "{locale}: reply-instruction-approve-deny should preserve {expected:?} verbatim; got {approve_deny:?}"
                );
            }

            let yesno_once = format_ftl_message(
                source,
                locale,
                "channel-approval-reply-instruction-yesno-once",
                &[("yes_command", "abc123 yes"), ("no_command", "abc123 no")],
            )
            .unwrap_or_else(|| {
                panic!("{locale}: channel-approval-reply-instruction-yesno-once should be defined")
            });
            for expected in ["abc123 yes", "abc123 no"] {
                assert!(
                    yesno_once.contains(expected),
                    "{locale}: reply-instruction-yesno-once should preserve {expected:?} verbatim; got {yesno_once:?}"
                );
            }

            let approve_deny_once = format_ftl_message(
                source,
                locale,
                "channel-approval-reply-instruction-approve-deny-once",
                &[("approve_command", "abc123 approve"), ("deny_command", "abc123 deny")],
            )
            .unwrap_or_else(|| {
                panic!(
                    "{locale}: channel-approval-reply-instruction-approve-deny-once should be defined"
                )
            });
            for expected in ["abc123 approve", "abc123 deny"] {
                assert!(
                    approve_deny_once.contains(expected),
                    "{locale}: reply-instruction-approve-deny-once should preserve {expected:?} verbatim; got {approve_deny_once:?}"
                );
            }
        }
    }

    #[test]
    fn telegram_voice_drop_en_wording_fits_audio_uploads() {
        // The parser accepts audio uploads as well as voice notes, and a
        // permanent retrieval failure includes files that are too big — the
        // advice must fit both, not steer a music-file sender to a microphone
        // or tell them to resend a file Telegram just refused.
        let en = include_str!("../locales/en/cli.ftl");
        let notice = |key, args| {
            format_ftl_message(en, "en", key, args)
                .unwrap_or_else(|| panic!("en: {key} should format"))
        };
        let too_long = notice(
            "channel-telegram-voice-drop-too-long",
            &[("limit_secs", "900")],
        );
        assert!(too_long.contains("900s limit"), "{too_long}");
        let unavailable = notice("channel-telegram-voice-drop-file-unavailable", &[]);
        assert!(
            unavailable.contains("smaller or shorter"),
            "retrieval-failure advice must cover the too-big case: {unavailable}"
        );
        for notice in [
            too_long,
            unavailable,
            notice("channel-telegram-voice-drop-empty-transcript", &[]),
        ] {
            assert!(
                notice.starts_with("⚠️ Audio message skipped:"),
                "every notice says what happened up front: {notice}"
            );
            assert!(
                !notice.contains("microphone") && !notice.contains("voice"),
                "wording must fit audio uploads, not just voice notes: {notice}"
            );
        }
    }

    #[test]
    fn channel_approval_en_catalogue_matches_expected_literals() {
        // Byte-exact regression guard: the `en` values are the
        // source of truth the button/text-reply adapters compose their
        // rendered prompts from. Pinning them here proves a future catalogue
        // edit can't silently change the English UI text.
        type ExpectedCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

        let en = include_str!("../locales/en/cli.ftl");
        let cases: &[ExpectedCase<'_>] = &[
            ("channel-approval-heading", &[], "Tool approval required"),
            ("channel-approval-heading-shout", &[], "APPROVAL REQUIRED"),
            ("channel-approval-tool-label", &[], "Tool"),
            ("channel-approval-args-label", &[], "Args"),
            ("channel-approval-btn-approve", &[], "Approve"),
            ("channel-approval-btn-deny", &[], "Deny"),
            ("channel-approval-btn-always", &[], "Always"),
            (
                "channel-approval-tap-instruction",
                &[],
                "Tap a button below:",
            ),
            (
                "channel-approval-reply-instruction-yesno",
                &[
                    ("yes_command", "abc123 yes"),
                    ("no_command", "abc123 no"),
                    ("always_command", "abc123 always"),
                ],
                "Reply: \"abc123 yes\", \"abc123 no\", or \"abc123 always\"",
            ),
            (
                "channel-approval-reply-instruction-approve-deny",
                &[
                    ("approve_command", "abc123 approve"),
                    ("deny_command", "abc123 deny"),
                    ("always_command", "abc123 always"),
                ],
                "Reply `abc123 approve` / `abc123 deny` / `abc123 always`.",
            ),
            (
                "channel-approval-reply-instruction-yesno-once",
                &[("yes_command", "abc123 yes"), ("no_command", "abc123 no")],
                "Reply: \"abc123 yes\" or \"abc123 no\"",
            ),
            (
                "channel-approval-reply-instruction-approve-deny-once",
                &[
                    ("approve_command", "abc123 approve"),
                    ("deny_command", "abc123 deny"),
                ],
                "Reply `abc123 approve` / `abc123 deny`.",
            ),
            ("channel-telegram-approval-ack-approved", &[], "Approved"),
            (
                "channel-telegram-approval-ack-always-approved",
                &[],
                "Always approved",
            ),
            ("channel-telegram-approval-ack-denied", &[], "Denied"),
            (
                "channel-telegram-approval-ack-not-accepted",
                &[],
                "Approval not accepted",
            ),
            (
                "channel-telegram-approval-ack-unknown",
                &[],
                "Unknown action",
            ),
            ("channel-discord-approval-btn-allow-once", &[], "Allow once"),
            (
                "channel-discord-approval-btn-allow-session",
                &[],
                "Allow this session",
            ),
            (
                "channel-discord-approval-btn-allow-always",
                &[],
                "Always allow",
            ),
            ("channel-approval-title", &[("tool", "git")], "Approve git?"),
            ("channel-approval-opt-allow-once", &[], "Allow once"),
            ("channel-approval-opt-allow-always", &[], "Always allow"),
            ("channel-approval-opt-reject", &[], "Reject"),
            (
                "channel-approval-opt-reject-with-edit",
                &[],
                "Reject with edit",
            ),
        ];
        for (key, args, expected) in cases {
            let value = format_ftl_message(en, "en", key, args)
                .unwrap_or_else(|| panic!("en: {key} should format"));
            assert_eq!(&value, expected, "en: {key} literal drifted");
        }
    }

    #[test]
    fn channel_approval_keys_resolve_via_required_apis_without_sentinel() {
        // Exercises the production entry point (`get_required_cli_string*`)
        // rather than only the raw locale sources, pinned to English via the
        // existing test-only helper (locale is a process-wide `OnceLock`, so
        // a live locale switch isn't available mid-test-binary) so a typo'd
        // key at a call site would show up as the `{key}` missing-string
        // sentinel here exactly as it would in production.
        for key in CHANNEL_APPROVAL_ARGLESS_KEYS {
            let value = get_english_cli_string_with_args(key, &[]);
            assert_ne!(
                value,
                format!("{{{key}}}"),
                "{key} resolved to the missing-string sentinel"
            );
        }
        for (key, args) in [
            ("channel-approval-title", &[("tool", "git")][..]),
            (
                "channel-approval-reply-instruction-yesno",
                &[
                    ("yes_command", "abc123 yes"),
                    ("no_command", "abc123 no"),
                    ("always_command", "abc123 always"),
                ][..],
            ),
            (
                "channel-approval-reply-instruction-approve-deny",
                &[
                    ("approve_command", "abc123 approve"),
                    ("deny_command", "abc123 deny"),
                    ("always_command", "abc123 always"),
                ][..],
            ),
            (
                "channel-approval-reply-instruction-yesno-once",
                &[("yes_command", "abc123 yes"), ("no_command", "abc123 no")][..],
            ),
            (
                "channel-approval-reply-instruction-approve-deny-once",
                &[
                    ("approve_command", "abc123 approve"),
                    ("deny_command", "abc123 deny"),
                ][..],
            ),
        ] {
            let value = get_english_cli_string_with_args(key, args);
            assert_ne!(
                value,
                format!("{{{key}}}"),
                "{key} resolved to the missing-string sentinel"
            );
        }
    }
}

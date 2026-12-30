//! Fluent helpers for tool-facing strings.

use fluent::{FluentArgs, FluentBundle, FluentResource};
use std::collections::HashMap;
use std::sync::OnceLock;

static TOOL_STRINGS: OnceLock<HashMap<String, String>> = OnceLock::new();
static TOOL_FTL_SOURCES: OnceLock<ToolFtlSources> = OnceLock::new();
static LOCALE: OnceLock<String> = OnceLock::new();

/// English tool strings, embedded here rather than pulled from
/// `zeroclaw-runtime` so the dependency direction (runtime -> tools) stays
/// intact. The file is mirrored from the canonical runtime catalogue by
/// `cargo generate installers tools-en-ftl`; CI fails on drift. Reading the
/// runtime copy directly would reach outside this crate, and `cargo package`
/// copies only the package directory.
const EN_TOOLS_FTL: &str = include_str!("../locales/en/tools.ftl");

struct ToolFtlSources {
    locale: String,
    disk: Option<String>,
}

pub(crate) fn get_tool_string(key: &str) -> Option<String> {
    let map = TOOL_STRINGS.get_or_init(|| load_tool_strings(active_locale()));
    map.get(key).cloned()
}

pub(crate) fn get_required_tool_string(key: &str) -> String {
    get_tool_string(key).unwrap_or_else(|| missing_tool_string(key))
}

pub(crate) fn get_required_tool_string_with_args(key: &str, args: &[(&str, &str)]) -> String {
    format_tool_string_with_args(tool_ftl_sources(), key, args)
        .unwrap_or_else(|| missing_tool_string(key))
}

fn active_locale() -> &'static str {
    LOCALE.get_or_init(detect_locale).as_str()
}

fn tool_ftl_sources() -> &'static ToolFtlSources {
    TOOL_FTL_SOURCES.get_or_init(|| load_tool_ftl_sources(active_locale()))
}

fn load_tool_strings(locale: &str) -> HashMap<String, String> {
    let mut map = format_ftl_messages(EN_TOOLS_FTL, "en");
    if locale != "en"
        && let Some(locale_ftl) = load_ftl_from_disk(locale)
    {
        map.extend(format_ftl_messages(&locale_ftl, locale));
    }
    map
}

fn load_tool_ftl_sources(locale: &str) -> ToolFtlSources {
    ToolFtlSources {
        locale: locale.to_string(),
        disk: (locale != "en")
            .then(|| load_ftl_from_disk(locale))
            .flatten(),
    }
}

fn format_tool_string_with_args(
    sources: &ToolFtlSources,
    key: &str,
    args: &[(&str, &str)],
) -> Option<String> {
    if let Some(locale_ftl) = sources.disk.as_deref()
        && let Some(value) = format_ftl_message(locale_ftl, &sources.locale, key, args)
    {
        return Some(value);
    }
    format_ftl_message(EN_TOOLS_FTL, "en", key, args)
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

/// The catalogue for `locale`, or for its language when the region has none
/// ("fr-FR" → "fr"), as an OS usually reports the region and the catalogues
/// are per language.
fn load_ftl_from_disk(locale: &str) -> Option<String> {
    catalogue_candidates(locale).into_iter().find_map(|code| {
        let path = zeroclaw_config::schema::ftl_locale_dir(code)
            .ok()?
            .join("tools.ftl");
        std::fs::read_to_string(path).ok()
    })
}

fn catalogue_candidates(locale: &str) -> Vec<&str> {
    let mut candidates = vec![locale];
    if let Some((language, _)) = locale.split_once('-') {
        candidates.push(language);
    }
    candidates
}

fn missing_tool_string(key: &str) -> String {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            .with_attrs(::serde_json::json!({"error_key": "i18n.missing_tool_string", "key": key})),
        "missing tool Fluent string"
    );
    format!("{{{key}}}")
}

fn detect_locale() -> String {
    if let Ok(custom) = std::env::var("ZEROCLAW_CONFIG_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let path = std::path::PathBuf::from(trimmed).join("config.toml");
            if let Some(locale) = std::fs::read_to_string(path)
                .ok()
                .and_then(|c| c.parse::<toml::Table>().ok())
                .and_then(locale_from_table)
            {
                return locale;
            }
        }
    }

    if let Some(base) = directories::BaseDirs::new() {
        let candidates = [
            base.home_dir().join(".zeroclaw/config.toml"),
            base.config_dir().join("zeroclaw/config.toml"),
        ];
        for path in candidates {
            if let Some(locale) = std::fs::read_to_string(path)
                .ok()
                .and_then(|c| c.parse::<toml::Table>().ok())
                .and_then(locale_from_table)
            {
                return locale;
            }
        }
    }

    locale_from_system().unwrap_or_else(|| "en".to_string())
}

/// Auto-detect locale from the OS when config sets none. Same as
/// `zeroclaw-runtime`'s `i18n::detect_locale`: `sys-locale` is
/// cross-platform — on Unix it checks `LANGUAGE` > `LC_ALL` > `LC_MESSAGES` >
/// `LANG`, and on Windows/macOS it queries the OS directly.
fn locale_from_system() -> Option<String> {
    pick_locale(sys_locale::get_locales())
}

/// Pure: take the first candidate that isn't a POSIX "no locale" sentinel.
/// Walks every candidate rather than just the first: `LC_ALL=C` (common in
/// CI/containers to force deterministic tool output) would otherwise shadow
/// a perfectly usable `LANG=zh_CN.UTF-8` and we'd give up instead of trying it.
fn pick_locale(mut candidates: impl Iterator<Item = String>) -> Option<String> {
    candidates.find_map(|raw| normalized_env_locale(&raw))
}

/// Pure: normalize a raw env-var locale value, rejecting the POSIX
/// "no locale configured" sentinels ("", "C", "POSIX").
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

fn locale_from_table(table: toml::Table) -> Option<String> {
    let locale = table.get("locale")?.as_str()?.trim();
    (!locale.is_empty()).then(|| normalize_locale(locale))
}

fn normalize_locale(raw: &str) -> String {
    raw.split(['.', '@'])
        .next()
        .unwrap_or(raw)
        .replace('_', "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_env_locale_rejects_posix_sentinels() {
        assert_eq!(normalized_env_locale(""), None);
        assert_eq!(normalized_env_locale("   "), None);
        assert_eq!(normalized_env_locale("C"), None);
        assert_eq!(normalized_env_locale("posix"), None);
    }

    #[test]
    fn normalized_env_locale_normalizes_posix_format() {
        assert_eq!(
            normalized_env_locale("zh_CN.UTF-8"),
            Some("zh-CN".to_string())
        );
        assert_eq!(normalized_env_locale(" ja "), Some("ja".to_string()));
    }

    #[test]
    fn pick_locale_skips_posix_sentinel_to_find_a_usable_candidate() {
        let candidates = ["C".to_string(), "zh-CN".to_string()];
        assert_eq!(
            pick_locale(candidates.into_iter()),
            Some("zh-CN".to_string())
        );
    }

    #[test]
    fn catalogue_candidates_fall_back_from_region_to_language() {
        assert_eq!(catalogue_candidates("fr-FR"), ["fr-FR", "fr"]);
        assert_eq!(catalogue_candidates("zh-CN"), ["zh-CN", "zh"]);
        assert_eq!(catalogue_candidates("ja"), ["ja"]);
    }

    #[test]
    fn pick_locale_returns_none_when_all_candidates_are_sentinels() {
        let candidates = ["C".to_string(), "POSIX".to_string(), "".to_string()];
        assert_eq!(pick_locale(candidates.into_iter()), None);
    }

    #[test]
    fn file_download_schema_strings_are_in_tools_catalogue() {
        assert!(
            get_required_tool_string("tool-file-download-param-document-id").contains("document")
        );
        let value = get_required_tool_string_with_args(
            "tool-file-download-error-status",
            &[("status", "404 Not Found")],
        );
        assert!(value.contains("404 Not Found"));
    }

    #[test]
    fn model_routing_profile_errors_use_translation_and_english_fallback() {
        let args = [("agent", "coder"), ("profile", "shared")];
        for kind in ["risk", "runtime"] {
            let cases = [
                (
                    format!("tool-model-routing-config-error-missing-{kind}-profile"),
                    format!("agent `coder` references missing {kind} profile `shared`"),
                ),
                (
                    format!("tool-model-routing-config-error-shared-{kind}-profile"),
                    format!(
                        "{kind} profile `shared` is shared by another agent; refusing an agent-scoped mutation"
                    ),
                ),
                (
                    format!("tool-model-routing-config-error-{kind}-profile-collision"),
                    format!(
                        "{kind} profile `shared` already exists; refusing to overwrite it while isolating agent `coder`"
                    ),
                ),
            ];
            for (key, english) in cases {
                let mut sources = ToolFtlSources {
                    locale: "fr".to_string(),
                    disk: Some(format!(
                        "{key} = Agent {{$agent}}, profil {{$profile}} : modification refusee."
                    )),
                };
                assert_eq!(
                    format_tool_string_with_args(&sources, &key, &args).as_deref(),
                    Some("Agent coder, profil shared : modification refusee.")
                );
                sources.disk = Some("unrelated-key = Autre message".to_string());
                assert_eq!(
                    format_tool_string_with_args(&sources, &key, &args).as_deref(),
                    Some(english.as_str())
                );
            }
        }
    }

    #[test]
    fn goal_model_call_strings_use_translation_and_english_fallback() {
        for (key, args, english, translated) in [
            (
                "tool-model-call-gate-goal-unsupported",
                vec![],
                "This tool is temporarily unavailable during a Goal because its model usage cannot yet be accounted. No request was sent; the Goal can continue.",
                "Appel indisponible.",
            ),
            (
                "tool-model-routing-config-error-probe-not-admitted",
                vec![("alias", "example.primary")],
                "The change to `example.primary` was saved and kept, but its availability probe was not admitted, so the change is unvalidated.",
                "Verification indisponible pour example.primary.",
            ),
        ] {
            let template = if args.is_empty() {
                "Appel indisponible."
            } else {
                "Verification indisponible pour {$alias}."
            };
            let mut sources = ToolFtlSources {
                locale: "fr".to_string(),
                disk: Some(format!("{key} = {template}")),
            };
            assert_eq!(
                format_tool_string_with_args(&sources, key, &args).as_deref(),
                Some(translated)
            );
            sources.disk = Some("unrelated-key = Autre message".to_string());
            assert_eq!(
                format_tool_string_with_args(&sources, key, &args).as_deref(),
                Some(english)
            );
        }
    }
}

use fluent::{FluentArgs, FluentResource, concurrent::FluentBundle};
use num_format::{Locale as NumberLocale, ToFormattedString};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use unic_langid::LanguageIdentifier;

static STRINGS: OnceLock<HashMap<String, String>> = OnceLock::new();
static FTL_BUNDLES: OnceLock<FtlBundles> = OnceLock::new();
static LOCALE_STRINGS: OnceLock<HashMap<String, String>> = OnceLock::new();
static FTL_SOURCES: OnceLock<FtlSources> = OnceLock::new();
static LOCALE: OnceLock<String> = OnceLock::new();
static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();
static REPORTED_MISSING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

const EN_FTL: &str = include_str!("../locales/en/zerocode.ftl");

struct FtlSources {
    locale: String,
    disk: Option<String>,
}

struct FtlBundles {
    english: FluentBundle<FluentResource>,
    disk: Option<FluentBundle<FluentResource>>,
}

impl FtlBundles {
    fn format(&self, key: &str, args: &[(&str, &str)]) -> Option<String> {
        self.disk
            .as_ref()
            .and_then(|bundle| format_ftl_message(bundle, key, args))
            .or_else(|| format_ftl_message(&self.english, key, args))
    }
}

/// Initialise i18n with the active locale and the resolved client config dir.
/// The config dir is where downloaded locale FTL is read from (and where the
/// Locale pane writes it), so passing it explicitly keeps the read and write
/// paths consistent with a `--config-dir` flag — no env-var coupling.
pub fn init(locale: &str, config_dir: &std::path::Path) {
    let _ = CONFIG_DIR.set(config_dir.to_path_buf());
    let locale = LOCALE.get_or_init(|| normalize_locale(locale));
    FTL_SOURCES.get_or_init(|| load_ftl_sources(locale));
    locale_strings(locale);
    STRINGS.get_or_init(|| load_strings(locale));
    FTL_BUNDLES.get_or_init(|| load_ftl_bundles(locale));
}

/// Whether [`init`] has already bound this process to a config directory.
///
/// `t` and `t_args` can fill their caches without this, and those caches
/// cannot be replaced. Callers that format user-facing text before `init`
/// must keep the message as data and print it afterwards.
pub(crate) fn is_initialized() -> bool {
    CONFIG_DIR.get().is_some()
}

/// Initialise from a config directory before a startup error is printed.
/// A missing or unreadable locale falls back to English. The embedded catalogue
/// still supplies any key the selected locale has not translated.
pub fn init_from_config_dir(config_dir: &std::path::Path) {
    let locale = locale_from_config_dir(config_dir).unwrap_or_else(|| "en".to_string());
    init(&locale, config_dir);
}

pub fn t(key: &str) -> String {
    let map = STRINGS.get_or_init(|| load_strings(active_locale()));
    if let Some(value) = map.get(key) {
        return value.clone();
    }
    record_missing(key);
    format!("{{{key}}}")
}

/// Optional lookup for keys that legitimately may not exist (e.g. derived
/// override keys with a code-side fallback). Returns `None` on miss without
/// recording it as a missing-translation warning.
pub fn try_t(key: &str) -> Option<String> {
    let map = STRINGS.get_or_init(|| load_strings(active_locale()));
    map.get(key).cloned()
}

/// Look up a key only in the active non-English catalogue. Config metadata's
/// canonical English fallback arrives from the daemon, so the embedded or
/// downloaded English catalogue must not replace newer wire text.
pub fn try_t_locale(key: &str) -> Option<String> {
    let locale = active_locale();
    if locale == "en" || locale.starts_with("en-") {
        return None;
    }
    locale_strings(locale).get(key).cloned()
}

pub fn t_args(key: &str, args: &[(&str, &str)]) -> String {
    let bundles = FTL_BUNDLES.get_or_init(|| load_ftl_bundles(active_locale()));
    if let Some(value) = bundles.format(key, args) {
        return value;
    }
    record_missing(key);
    format!("{{{key}}}")
}

/// Format a token count using the active UI locale's CLDR grouping rules.
pub fn format_grouped_integer(value: u64) -> String {
    format_grouped_integer_for_locale(value, active_locale())
}

/// Format a USD amount with locale-aware grouping and decimal punctuation.
/// Six fractional digits match Goal's existing cost-limit precision.
pub fn format_grouped_usd(value: f64) -> Option<String> {
    format_grouped_usd_for_locale(value, active_locale())
}

fn number_locale(locale: &str) -> NumberLocale {
    let normalized = normalize_locale(locale);
    let exact = normalized.replace('-', "_");
    NumberLocale::from_name(&exact)
        .or_else(|_| NumberLocale::from_name(normalized.split('-').next().unwrap_or("en")))
        .unwrap_or(NumberLocale::en)
}

fn format_grouped_integer_for_locale(value: u64, locale: &str) -> String {
    value.to_formatted_string(&number_locale(locale))
}

fn format_grouped_usd_for_locale(value: f64, locale: &str) -> Option<String> {
    if !value.is_finite() {
        return None;
    }

    let locale = number_locale(locale);
    let sign = if value.is_sign_negative() {
        locale.minus_sign()
    } else {
        ""
    };
    let fixed = format!("{:.6}", value.abs());
    let (whole, fraction) = fixed.split_once('.')?;
    let whole = whole.parse::<u64>().ok()?;
    Some(format!(
        "{sign}{}{decimal}{fraction}",
        whole.to_formatted_string(&locale),
        decimal = locale.decimal(),
    ))
}

pub fn detect_locale() -> String {
    locale_from_config().unwrap_or_else(|| "en".to_string())
}

pub fn normalize_locale(raw: &str) -> String {
    raw.split('.').next().unwrap_or(raw).replace('_', "-")
}

fn active_locale() -> &'static str {
    LOCALE.get_or_init(detect_locale).as_str()
}

fn load_strings(locale: &str) -> HashMap<String, String> {
    let mut map = format_ftl_messages(EN_FTL, "en");
    map.extend(locale_strings(locale).clone());
    map
}

fn locale_strings(locale: &str) -> &'static HashMap<String, String> {
    LOCALE_STRINGS.get_or_init(|| {
        let sources = FTL_SOURCES.get_or_init(|| load_ftl_sources(locale));
        sources
            .disk
            .as_deref()
            .map(|source| format_ftl_messages(source, &sources.locale))
            .unwrap_or_default()
    })
}

fn format_ftl_messages(ftl_source: &str, locale: &str) -> HashMap<String, String> {
    let bundle = build_ftl_bundle(ftl_source, locale);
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

fn load_ftl_from_disk(locale: &str) -> Option<String> {
    let filename = format!("{locale}/zerocode.ftl");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(explicit) = std::env::var("ZEROCODE_LOCALE_DIR") {
        candidates.push(PathBuf::from(explicit).join(&filename));
    }
    candidates.push(config_dir().join("data").join("ftl").join(&filename));
    for path in candidates {
        if let Ok(content) = std::fs::read_to_string(&path) {
            return Some(content);
        }
    }
    None
}

/// Resolve the ZeroClaw config directory with the same precedence as
/// `client::resolve_config_dir`: the `--config-dir` flag (passed to `init` and
/// cached in `CONFIG_DIR`) first, then `ZEROCLAW_CONFIG_DIR`, then `~/.zeroclaw`.
/// This keeps the FTL read path aligned with the flag the rest of zerocode uses.
pub(crate) fn config_dir() -> PathBuf {
    if let Some(dir) = CONFIG_DIR.get() {
        return dir.clone();
    }
    if let Ok(custom) = std::env::var("ZEROCLAW_CONFIG_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    directories::BaseDirs::new()
        .map(|b| b.home_dir().join(".zeroclaw"))
        .unwrap_or_else(|| PathBuf::from(".zeroclaw"))
}

fn locale_from_config() -> Option<String> {
    locale_from_config_dir(&config_dir())
}

/// Path-pure core of [`locale_from_config`]: read the `locale` key from
/// `<dir>/zerocode-config.toml`. Kept separate so the read path can be tested
/// against the writer's filename without touching process-global state.
fn locale_from_config_dir(dir: &std::path::Path) -> Option<String> {
    let contents = std::fs::read_to_string(dir.join("zerocode-config.toml")).ok()?;
    let table = contents.parse::<toml::Table>().ok()?;
    let locale = table.get("locale").and_then(|v| v.as_str())?;
    let trimmed = locale.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(normalize_locale(trimmed))
}

fn load_ftl_sources(locale: &str) -> FtlSources {
    FtlSources {
        locale: locale.to_string(),
        disk: (locale != "en")
            .then(|| load_ftl_from_disk(locale))
            .flatten(),
    }
}

fn load_ftl_bundles(locale: &str) -> FtlBundles {
    // Match the existing process-lifetime locale snapshot, caching structure,
    // not formatted labels: callers supply new argument values on each draw.
    let sources = FTL_SOURCES.get_or_init(|| load_ftl_sources(locale));
    FtlBundles {
        english: build_ftl_bundle(EN_FTL, "en"),
        disk: sources
            .disk
            .as_deref()
            .map(|source| build_ftl_bundle(source, &sources.locale)),
    }
}

fn build_ftl_bundle(ftl_source: &str, locale: &str) -> FluentBundle<FluentResource> {
    let resource =
        FluentResource::try_new(ftl_source.to_string()).unwrap_or_else(|(resource, _)| resource);
    let language_identifier: LanguageIdentifier = match locale.parse() {
        Ok(identifier) => identifier,
        Err(_) => "en"
            .parse()
            .expect("static English Fluent locale must parse"),
    };
    let mut bundle = FluentBundle::new_concurrent(vec![language_identifier]);
    bundle.set_use_isolating(false);
    let _ = bundle.add_resource(resource);
    bundle
}

fn format_ftl_message(
    bundle: &FluentBundle<FluentResource>,
    key: &str,
    args: &[(&str, &str)],
) -> Option<String> {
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

fn record_missing(key: &str) {
    let set = REPORTED_MISSING.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock()
        && guard.insert(key.to_string())
    {
        eprintln!("zerocode: missing i18n key: {key}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn french_quickstart_goal_summary_distinguishes_publication_and_known_zero() {
        let bundle = build_ftl_bundle(include_str!("../locales/fr/zerocode.ftl"), "fr");
        let prepared = format_ftl_message(&bundle, "zc-quickstart-goal-preparation", &[]).unwrap();
        assert!(prepared.contains("ni enregistrée ni publiée"), "{prepared}");
        let published = format_ftl_message(
            &bundle,
            "zc-quickstart-goal-published-count",
            &[("count", "0")],
        )
        .unwrap();
        assert!(published.contains("enregistré et publié"), "{published}");
        assert!(published.contains('0'), "{published}");
        let unpublished =
            format_ftl_message(&bundle, "zc-quickstart-goal-not-published", &[]).unwrap();
        assert!(unpublished.contains("pas été publiée"), "{unpublished}");
        assert!(!unpublished.contains("enregistr"), "{unpublished}");
    }

    #[test]
    fn history_turn_notice_falls_back_without_reusing_localized_message_units() {
        let english = include_str!("../locales/en/zerocode.ftl");
        for (locale, source) in [
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ] {
            let bundles = FtlBundles {
                english: build_ftl_bundle(english, "en"),
                disk: Some(build_ftl_bundle(source, locale)),
            };
            let args = [
                ("reason", "limit"),
                ("dropped", "2"),
                ("kept", "1"),
                ("dropped-kind", "other"),
                ("kept-kind", "one"),
            ];
            let turns = bundles
                .format("zc-chat-history-trimmed-turns", &args)
                .unwrap();
            assert!(turns.contains("older turns dropped"), "{locale}: {turns}");
            assert!(turns.contains("turn kept"), "{locale}: {turns}");
            let old_key = "zc-chat-history-trimmed";
            assert_eq!(
                bundles.format(old_key, &args),
                format_ftl_message(bundles.disk.as_ref().unwrap(), old_key, &args),
                "legacy message units should remain localized for {locale}",
            );
        }
    }

    #[test]
    fn cached_bundles_format_fresh_arguments_and_preserve_fallback() {
        let bundles = FtlBundles {
            english: build_ftl_bundle(
                "greeting = Hello { $name }\nmissing = English { $name }\ninvalid = English { $name }\nattribute-only = English { $name }\n",
                "en",
            ),
            disk: Some(build_ftl_bundle(
                "greeting = Bonjour { $name }\ninvalid = { $unavailable }\nattribute-only =\n    .label = Locale attribute\n",
                "fr",
            )),
        };
        for name in ["first", "second"] {
            let args = [("name", name)];
            assert_eq!(
                bundles.format("greeting", &args),
                Some(format!("Bonjour {name}"))
            );
            for key in ["missing", "invalid", "attribute-only"] {
                assert_eq!(bundles.format(key, &args), Some(format!("English {name}")));
            }
        }
        assert_eq!(bundles.format("greeting", &[]), None);
        assert_eq!(bundles.format("absent", &[]), None);
    }

    #[test]
    fn cached_bundles_recover_valid_messages_from_malformed_resource() {
        let source = "valid = Value { $value }\nbroken = {\n";
        assert!(FluentResource::try_new(source.to_string()).is_err());
        let bundle = build_ftl_bundle(source, "not a valid locale");
        assert_eq!(
            bundle.locales,
            vec!["en".parse::<LanguageIdentifier>().unwrap()]
        );
        for value in ["one", "two"] {
            assert_eq!(
                format_ftl_message(&bundle, "valid", &[("value", value)]),
                Some(format!("Value {value}"))
            );
        }
        assert_eq!(format_ftl_message(&bundle, "broken", &[]), None);
    }

    #[test]
    fn t_args_reuses_initialized_bundles() {
        let key = "zc-error-daemon-version-mismatch";
        let first_args = [("client_version", "0.8.1"), ("server_version", "0.8.0")];
        let first = t_args(key, &first_args);
        let bundles = FTL_BUNDLES.get().expect("t_args initializes its bundles");
        let pattern = bundles.english.get_message(key).unwrap().value().unwrap();
        assert_eq!(first, bundles.format(key, &first_args).unwrap());

        let next_args = [("client_version", "0.8.3"), ("server_version", "0.8.2")];
        assert_eq!(
            t_args(key, &next_args),
            bundles.format(key, &next_args).unwrap()
        );
        let reused = FTL_BUNDLES.get().unwrap();
        assert!(std::ptr::eq(bundles, reused));
        assert!(std::ptr::eq(
            pattern,
            reused.english.get_message(key).unwrap().value().unwrap()
        ));
        assert_eq!(
            t_args("zc-definitely-not-a-real-key", &[]),
            "{zc-definitely-not-a-real-key}"
        );
    }

    #[test]
    fn cached_bundle_supports_concurrent_arguments() {
        let bundle = build_ftl_bundle("value = Current { $value }", "en");
        std::thread::scope(|scope| {
            for value in ["first", "second"] {
                let bundle = &bundle;
                scope.spawn(move || {
                    assert_eq!(
                        format_ftl_message(bundle, "value", &[("value", value)]),
                        Some(format!("Current {value}"))
                    );
                });
            }
        });
    }

    #[test]
    #[ignore = "bounded formatting timing comparison; run explicitly with --ignored --nocapture"]
    fn parameterized_bundle_timing() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 200;
        let key = "zc-error-daemon-version-mismatch";
        let args = [("client_version", "0.8.1"), ("server_version", "0.8.0")];
        let bundle = build_ftl_bundle(EN_FTL, "en");
        let expected = format_ftl_message(&bundle, key, &args).unwrap();
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            let fresh = build_ftl_bundle(black_box(EN_FTL), "en");
            assert_eq!(
                format_ftl_message(&fresh, key, black_box(&args)).unwrap(),
                expected
            );
        }
        let reparsed = start.elapsed();
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            assert_eq!(
                format_ftl_message(black_box(&bundle), key, black_box(&args)).unwrap(),
                expected
            );
        }
        eprintln!(
            "{ITERATIONS} formats: reparse={reparsed:?}, cached={:?}",
            start.elapsed()
        );
    }

    #[test]
    fn en_catalogue_parses() {
        let map = format_ftl_messages(EN_FTL, "en");
        assert!(map.contains_key("zc-pane-dashboard"));
        assert!(map.contains_key("zc-pane-chat"));
        assert!(map.contains_key("zc-sidebar-title"));
        let mismatch = format_ftl_message(
            &build_ftl_bundle(EN_FTL, "en"),
            "zc-error-daemon-version-mismatch",
            &[("client_version", "0.8.1"), ("server_version", "0.8.0")],
        )
        .unwrap();
        assert!(mismatch.contains("0.8.1"));
        assert!(mismatch.contains("0.8.0"));
    }

    #[test]
    fn config_metadata_catalogues_have_stable_keys_and_translations() {
        let english = format_ftl_messages(EN_FTL, "en");
        let metadata_keys: HashSet<String> = english
            .keys()
            .filter(|key| {
                key.starts_with("zc-config-group-")
                    || (key.starts_with("zc-config-section-")
                        && (key.ends_with("-label") || key.ends_with("-help")))
            })
            .cloned()
            .collect();
        assert_eq!(metadata_keys.len(), 72);

        let catalogues = [
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];
        for (locale, source) in catalogues {
            let map = format_ftl_messages(source, locale);
            for key in &metadata_keys {
                let value = map
                    .get(key)
                    .unwrap_or_else(|| panic!("{locale} catalogue missing metadata key `{key}`"));
                assert!(
                    !value.trim().is_empty(),
                    "{locale} metadata key `{key}` resolved to an empty value"
                );
            }
        }

        let representatives = [
            (
                "es",
                include_str!("../locales/es/zerocode.ftl"),
                "zc-config-group-foundation",
                "Fundamentos",
                "zc-config-section-providers-models-label",
                "Proveedores de modelos",
            ),
            (
                "fr",
                include_str!("../locales/fr/zerocode.ftl"),
                "zc-config-group-foundation",
                "Fondations",
                "zc-config-section-providers-models-label",
                "Fournisseurs de modèles",
            ),
            (
                "ja",
                include_str!("../locales/ja/zerocode.ftl"),
                "zc-config-group-foundation",
                "基盤",
                "zc-config-section-providers-models-label",
                "モデルプロバイダー",
            ),
            (
                "zh-CN",
                include_str!("../locales/zh-CN/zerocode.ftl"),
                "zc-config-group-foundation",
                "基础",
                "zc-config-section-providers-models-label",
                "模型提供商",
            ),
        ];
        for (locale, source, group_key, group_value, section_key, section_value) in representatives
        {
            let map = format_ftl_messages(source, locale);
            assert_eq!(map.get(group_key).map(String::as_str), Some(group_value));
            assert_eq!(
                map.get(section_key).map(String::as_str),
                Some(section_value)
            );
        }
    }

    // Every Config-pane key the zerocode UI section renders must resolve
    // through the *same* Fluent bundle the TUI uses, never falling back to the
    // raw `{key}` identifier. Code and catalog can drift independently, so this
    // pins the exact keys `zerocode_pane.rs` looks up for the Todo tracker UI.
    #[test]
    fn todo_tracker_config_keys_resolve() {
        let map = format_ftl_messages(EN_FTL, "en");
        const KEYS: &[&str] = &[
            // Section tabs
            "zc-zerocode-tab-todo-tracker",
            // Todo tracker section
            "zc-zerocode-tracker-panel-title",
            "zc-zerocode-tracker-enabled",
            "zc-zerocode-tracker-enabled-at-start",
            "zc-zerocode-tracker-location",
            "zc-zerocode-tracker-width",
            "zc-zerocode-tracker-max-height",
            "zc-zerocode-tracker-saved",
            "zc-zerocode-tracker-saved-env-override",
            "zc-zerocode-tracker-saved-resolve-error",
            "zc-zerocode-tracker-saved-still-invalid",
            "zc-zerocode-tracker-edit-refused",
            "zc-zerocode-tracker-edit-number",
            "zc-zerocode-tracker-edit-bool",
            "zc-zerocode-tracker-edit-location",
            // Shared Config-pane validation/status keys
            "zc-zerocode-config-invalid-number",
            "zc-zerocode-config-positive-required",
            "zc-zerocode-config-save-mismatch",
            // Help hints
            "zc-zerocode-hint-toggle",
        ];
        for key in KEYS {
            let value = map
                .get(*key)
                .unwrap_or_else(|| panic!("catalog missing Config-pane key `{key}`"));
            assert!(
                !value.is_empty(),
                "catalog key `{key}` resolved to an empty string"
            );
            // `t()` must not fall back to the raw `{key}` brace form.
            assert_ne!(
                t(key),
                format!("{{{key}}}"),
                "key `{key}` renders as its raw identifier instead of a translation"
            );
        }
        let save_failed = format_ftl_message(
            &build_ftl_bundle(EN_FTL, "en"),
            "zc-zerocode-config-save-failed",
            &[("error", "disk unavailable")],
        )
        .expect("argument-bearing Config-pane save error key must format");
        assert!(save_failed.contains("disk unavailable"));
        assert_ne!(
            t_args(
                "zc-zerocode-config-save-failed",
                &[("error", "disk unavailable")]
            ),
            "{zc-zerocode-config-save-failed}"
        );

        // The malformed-section prompt carries the parser detail, so it is
        // argument-bearing too and cannot be checked by the no-arg loop above.
        let load_error = format_ftl_message(
            &build_ftl_bundle(EN_FTL, "en"),
            "zc-zerocode-tracker-load-error",
            &[("error", "invalid type: string")],
        )
        .expect("argument-bearing tracker load error key must format");
        assert!(load_error.contains("invalid type: string"));
        assert!(load_error.contains("[todotracker]"));
    }

    #[test]
    fn argument_messages_format_in_all_builtin_catalogues() {
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];

        for (locale, source) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            let timeout = format_ftl_message(
                &bundle,
                "zc-error-daemon-initialize-timeout",
                &[("seconds", "10")],
            )
            .unwrap_or_else(|| panic!("timeout message must format for {locale}"));
            assert!(timeout.contains("10"));

            let controls = format_ftl_message(
                &bundle,
                "zc-app-help-controls",
                &[("up", "↑"), ("down", "↓"), ("cancel", "Esc")],
            )
            .unwrap_or_else(|| panic!("help controls must format for {locale}"));
            assert!(controls.contains('↑'));
            assert!(controls.contains('↓'));
            assert!(controls.contains("Esc"));

            for key in [
                "zc-chat-status-working",
                "zc-chat-status-thinking",
                "zc-chat-status-responding",
                "zc-chat-status-awaiting-approval",
                "zc-chat-status-awaiting-input",
                "zc-chat-status-cancelling",
                "zc-dashboard-label-context",
                "zc-dashboard-label-code-context",
                "zc-dashboard-label-chat-context",
                "zc-dashboard-context-idle",
                "zc-dashboard-context-working",
                "zc-dashboard-context-blocked",
                "zc-dashboard-context-done",
            ] {
                assert!(
                    format_ftl_message(&bundle, key, &[]).is_some(),
                    "{key} must format for {locale}"
                );
            }
            for key in [
                "zc-dashboard-context-client-queue",
                "zc-dashboard-context-client-queue-paused",
            ] {
                let queue = format_ftl_message(&bundle, key, &[("count", "2")])
                    .unwrap_or_else(|| panic!("{key} must format for {locale}"));
                assert!(queue.contains('2'), "{key} must interpolate for {locale}");
            }
            let calling_tool = format_ftl_message(
                &bundle,
                "zc-chat-status-calling-tool",
                &[("tool", "git_diff")],
            )
            .unwrap_or_else(|| panic!("calling-tool status must format for {locale}"));
            assert!(calling_tool.contains("git_diff"));

            let picker_error = format_ftl_message(
                &bundle,
                "zc-sidebar-picker-error",
                &[("error", "socket closed")],
            )
            .unwrap_or_else(|| panic!("sidebar picker error must format for {locale}"));
            assert!(picker_error.contains("socket closed"));
        }
    }

    #[test]
    fn queue_paused_hints_name_the_send_key_in_all_locales() {
        use unicode_width::UnicodeWidthStr;

        // An empty send resumes the queue on every terminal; the Alt chord
        // types a character instead under macOS Terminal's default Option
        // key, so the hints must name the send key.
        let available_cells = 80 - crate::config::SidebarSection::default().width as usize - 2;
        for (locale, source) in [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ] {
            let bundle = build_ftl_bundle(source, locale);
            let unbound = format_ftl_message(&bundle, "zc-queue-paused-no-key-ghost", &[])
                .unwrap_or_else(|| panic!("unbound hint must format for {locale}"));
            assert!(!unbound.is_empty());
            assert!(unbound.width() <= available_cells, "{locale}: {unbound}");
            for key in ["Enter", "F5", "F6", "Alt+p", "Option+p", "⌥P"] {
                for id in [
                    "zc-queue-paused-single-key-ghost",
                    "zc-queue-missing-completion-single-key-ghost",
                ] {
                    let hint = format_ftl_message(&bundle, id, &[("key", key)])
                        .unwrap_or_else(|| panic!("{id} must format for {locale}"));
                    assert!(hint.contains(key), "{locale}/{id}: {hint}");
                    if id == "zc-queue-missing-completion-single-key-ghost" {
                        assert!(hint.width() <= available_cells, "{locale}/{key}: {hint}");
                    }
                }
            }
            for chord in ["Alt+p", "⌥P"] {
                let args = [("key", chord), ("send", "Enter")];
                let paused = format_ftl_message(&bundle, "zc-queue-paused-ghost", &args)
                    .unwrap_or_else(|| panic!("paused hint must format for {locale}"));
                assert!(paused.contains("Enter"), "{locale}: {paused}");
                assert!(paused.contains(chord), "{locale}: {paused}");
                let missing =
                    format_ftl_message(&bundle, "zc-queue-missing-completion-ghost", &args)
                        .unwrap_or_else(|| panic!("recovery hint must format for {locale}"));
                assert!(missing.contains("Enter"), "{locale}: {missing}");
                assert!(
                    missing.width() <= available_cells,
                    "{locale}/{chord}: {} cells exceed {available_cells}: {missing}",
                    missing.width()
                );
            }
        }
    }

    #[test]
    fn missing_completion_hint_fits_default_queue_dock_in_all_locales() {
        use unicode_width::UnicodeWidthStr;

        let available_cells = 80 - crate::config::SidebarSection::default().width as usize - 2;
        for (locale, source) in [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ] {
            let bundle = build_ftl_bundle(source, locale);
            for chord in ["Alt+p", "Option+p"] {
                let hint = format_ftl_message(
                    &bundle,
                    "zc-queue-missing-completion-ghost",
                    &[("key", chord), ("send", "Enter")],
                )
                .unwrap_or_else(|| panic!("recovery hint must format for {locale}"));
                assert!(hint.contains("Enter"), "{locale}: {hint}");
                assert!(
                    hint.width() <= available_cells,
                    "{locale}/{chord}: {} cells exceed {available_cells}: {hint}",
                    hint.width()
                );
            }
        }
    }

    #[test]
    fn tracked_session_config_errors_format_in_all_builtin_catalogues() {
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];

        for (locale, source) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            let range = format_ftl_message(
                &bundle,
                "zc-config-sessions-limit-range",
                &[("min", "1"), ("max", "32")],
            )
            .unwrap_or_else(|| panic!("session limit range must format for {locale}"));
            assert!(
                range.contains('1') && range.contains("32"),
                "{locale}: {range}"
            );
            let malformed = format_ftl_message(
                &bundle,
                "zc-config-sessions-malformed",
                &[("path", "/tmp/zerocode-config.toml")],
            )
            .unwrap_or_else(|| panic!("malformed [sessions] must format for {locale}"));
            assert!(
                malformed.contains("/tmp/zerocode-config.toml"),
                "{locale}: {malformed}"
            );
            let invalid = format_ftl_message(&bundle, "zc-config-sessions-invalid", &[])
                .unwrap_or_else(|| panic!("invalid [sessions] must format for {locale}"));
            assert!(invalid.contains("[sessions]"), "{locale}: {invalid}");
        }
    }

    #[test]
    fn spawned_daemon_startup_failure_formats_in_all_builtin_catalogues() {
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];

        for (locale, source) in catalogues {
            let failure = format_ftl_message(
                &build_ftl_bundle(source, locale),
                "zc-error-spawned-daemon-startup",
                &[("details", "test failure")],
            )
            .unwrap_or_else(|| panic!("spawned-daemon failure must format for {locale}"));
            assert!(failure.contains("test failure"));
        }
    }

    #[test]
    fn spawned_daemon_readiness_messages_format_in_every_builtin_catalogue() {
        // The daemon-wait notice and its timeout guidance ship in the English
        // catalogue, which is the source of truth; the shipped non-English
        // catalogues are filled by the documented `cargo fluent fill` pass and
        // may not define them yet. `t_args` resolves the English source in that
        // case, so a non-English locale must still render an interpolated
        // message rather than the raw `{key}` brace form.
        const PATH: &str = "/tmp/zeroclaw-long-socket-path/daemon.sock";
        let args = [("path", PATH), ("seconds", "30")];
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];

        // Moving these two messages into the catalogue must not reword them.
        // These are the exact strings `await_spawned_daemon_ready` printed
        // before the change, with the same path and duration interpolation.
        let english = build_ftl_bundle(EN_FTL, "en");
        assert_eq!(
            format_ftl_message(&english, "zc-daemon-wait-notice", &args).unwrap(),
            format!("zerocode: waiting for daemon at {PATH} (up to 30s)…")
        );
        assert_eq!(
            format_ftl_message(&english, "zc-error-daemon-not-ready-timeout", &args).unwrap(),
            format!(
                "daemon did not become ready within 30s (socket: {PATH}); if the socket path is \
                 long, set ZEROCLAW_SOCKET to a shorter path or use a shorter --config-dir"
            )
        );

        for (locale, source) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            for key in ["zc-daemon-wait-notice", "zc-error-daemon-not-ready-timeout"] {
                // Mirrors the lookup order `t_args` performs: the active
                // locale's catalogue first, then the English fallback.
                let rendered = format_ftl_message(&bundle, key, &args)
                    .or_else(|| format_ftl_message(&english, key, &args))
                    .unwrap_or_else(|| panic!("`{key}` must render for {locale}"));

                assert!(
                    rendered.contains(PATH),
                    "`{key}` for {locale} dropped the socket path: {rendered}"
                );
                assert!(
                    rendered.contains("30"),
                    "`{key}` for {locale} dropped the readiness budget: {rendered}"
                );
                assert!(
                    !rendered.contains(&format!("{{{key}}}")),
                    "`{key}` for {locale} fell back to the raw brace form"
                );
            }

            // The timeout guidance has to stay actionable after formatting.
            let timeout = format_ftl_message(&bundle, "zc-error-daemon-not-ready-timeout", &args)
                .or_else(|| {
                    format_ftl_message(&english, "zc-error-daemon-not-ready-timeout", &args)
                })
                .expect("timeout guidance must render");
            assert!(
                timeout.contains("ZEROCLAW_SOCKET"),
                "`{locale}` lost the ZEROCLAW_SOCKET guidance: {timeout}"
            );
            assert!(
                timeout.contains("--config-dir"),
                "`{locale}` lost the --config-dir guidance: {timeout}"
            );
        }
    }

    #[test]
    fn client_settings_hints_resolve_in_every_catalogue_without_english_fallback() {
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];
        for (locale, source) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            for key in [
                "zc-zerocode-bindings-title",
                "zc-zerocode-locale-title",
                "zc-zerocode-binding-no-results",
                "zc-zerocode-binding-unbound",
                "zc-zerocode-hint-browse-matches",
                "zc-zerocode-hint-back",
                "zc-zerocode-hint-apply-theme",
                "zc-zerocode-hint-assign-theme",
                "zc-zerocode-hint-pick-theme",
                "zc-zerocode-hint-clear-theme",
                "zc-zerocode-hint-apply-preset",
                "zc-zerocode-hint-rebind",
                "zc-zerocode-hint-search",
                "zc-zerocode-hint-locale",
                "zc-zerocode-hint-connection",
                "zc-zerocode-hint-toggle",
                "zc-zerocode-hint-section",
                "zc-zerocode-connection-panel-title",
                "zc-zerocode-tracker-panel-title",
                "zc-zerocode-context-sections",
                "zc-zerocode-context-detail",
            ] {
                let rendered = format_ftl_message(&bundle, key, &[])
                    .unwrap_or_else(|| panic!("{locale} must define {key}"));
                assert!(!rendered.is_empty(), "{locale}: {key}");
            }
            let query = format_ftl_message(
                &bundle,
                "zc-zerocode-binding-query",
                &[("query", "ctrl"), ("matched", "33"), ("total", "187")],
            )
            .unwrap_or_else(|| panic!("{locale} must format the search query"));
            assert!(
                query.contains("ctrl") && query.contains("33/187"),
                "{locale}: {query}"
            );
            let level = format_ftl_message(&bundle, "zc-zerocode-context-detail", &[]).unwrap();
            let page = format_ftl_message(&bundle, "zc-zerocode-tab-bindings", &[]).unwrap();
            let context = format_ftl_message(
                &bundle,
                "zc-zerocode-footer-context",
                &[("level", &level), ("page", &page)],
            )
            .unwrap_or_else(|| panic!("{locale} must format the footer context"));
            assert!(
                context.contains(&level) && context.contains(&page),
                "{locale}: {context}"
            );
        }
    }

    #[test]
    fn doctor_persistence_keys_present_in_all_builtin_catalogues() {
        // The Doctor view surfaces four persistence keys in the detail panel.
        // Every shipped catalogue must define them so the operator-facing
        // diagnostics never fall back to a bare `{key}` placeholder.
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];

        for (locale, source) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            for key in [
                "zc-doctor-error-daemon-timeout",
                "zc-doctor-partial-banner",
                "zc-doctor-partial-hint",
            ] {
                assert!(
                    format_ftl_message(&bundle, key, &[]).is_some(),
                    "{key} must be defined for {locale}"
                );
            }

            let log_path = format_ftl_message(
                &bundle,
                "zc-doctor-log-path",
                &[("path", "/tmp/trace-2026-08-01.jsonl")],
            )
            .unwrap_or_else(|| panic!("zc-doctor-log-path must format for {locale}"));
            assert!(
                log_path.contains("/tmp/trace-2026-08-01.jsonl"),
                "zc-doctor-log-path must embed the resolved path for {locale}: {log_path}"
            );
        }
    }

    #[test]
    fn daemon_process_labels_are_explicit_in_all_builtin_catalogues() {
        let catalogues = [
            ("en", EN_FTL, "Daemon Memory", "Daemon CPU"),
            (
                "es",
                include_str!("../locales/es/zerocode.ftl"),
                "Memoria del demonio",
                "CPU del demonio",
            ),
            (
                "fr",
                include_str!("../locales/fr/zerocode.ftl"),
                "Mémoire du démon",
                "CPU du démon",
            ),
            (
                "ja",
                include_str!("../locales/ja/zerocode.ftl"),
                "デーモンメモリ",
                "デーモン CPU",
            ),
            (
                "zh-CN",
                include_str!("../locales/zh-CN/zerocode.ftl"),
                "守护进程内存",
                "守护进程 CPU",
            ),
        ];

        for (locale, source, expected_memory, expected_cpu) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            assert_eq!(
                format_ftl_message(&bundle, "zc-dashboard-label-daemon-memory", &[]).as_deref(),
                Some(expected_memory),
                "daemon memory label for {locale}"
            );
            assert_eq!(
                format_ftl_message(&bundle, "zc-dashboard-label-daemon-cpu", &[]).as_deref(),
                Some(expected_cpu),
                "daemon CPU label for {locale}"
            );
        }
    }

    #[test]
    fn restore_sessions_messages_format_in_all_builtin_catalogues() {
        let catalogues = [
            ("en", EN_FTL),
            ("es", include_str!("../locales/es/zerocode.ftl")),
            ("fr", include_str!("../locales/fr/zerocode.ftl")),
            ("ja", include_str!("../locales/ja/zerocode.ftl")),
            ("zh-CN", include_str!("../locales/zh-CN/zerocode.ftl")),
        ];
        for (locale, source) in catalogues {
            let bundle = build_ftl_bundle(source, locale);
            let dropped = format_ftl_message(
                &bundle,
                "zc-app-restore-sessions-dropped",
                &[("count", "3")],
            )
            .unwrap_or_else(|| panic!("dropped message must format for {locale}"));
            assert!(dropped.contains('3'), "{locale}: {dropped}");
            let failed = format_ftl_message(
                &bundle,
                "zc-app-restore-sessions-save-failed",
                &[("error", "disk full")],
            )
            .unwrap_or_else(|| panic!("save-failed message must format for {locale}"));
            assert!(failed.contains("disk full"), "{locale}: {failed}");
            let other = format_ftl_message(
                &bundle,
                "zc-app-restore-sessions-other-window",
                &[("count", "2")],
            )
            .unwrap_or_else(|| panic!("other-window message must format for {locale}"));
            assert!(other.contains('2'), "{locale}: {other}");
        }
    }

    #[test]
    fn missing_key_returns_brace_form() {
        let value = t("zc-definitely-not-a-real-key");
        assert_eq!(value, "{zc-definitely-not-a-real-key}");
    }

    #[test]
    fn normalize_strips_encoding() {
        assert_eq!(normalize_locale("en_US.UTF-8"), "en-US");
        assert_eq!(normalize_locale("zh_CN.utf8"), "zh-CN");
        assert_eq!(normalize_locale("fr"), "fr");
    }

    #[test]
    fn goal_usage_numbers_follow_the_selected_locale() {
        assert_eq!(
            format_grouped_integer_for_locale(59_875_761, "en-US"),
            "59,875,761"
        );
        assert_eq!(
            format_grouped_integer_for_locale(59_875_761, "de-DE"),
            "59.875.761"
        );
        assert_eq!(
            format_grouped_usd_for_locale(12.3456, "en-US").as_deref(),
            Some("12.345600")
        );
        assert_eq!(
            format_grouped_usd_for_locale(12.3456, "de-DE").as_deref(),
            Some("12,345600")
        );
        assert!(format_grouped_usd_for_locale(f64::INFINITY, "en-US").is_none());
    }

    #[test]
    fn locale_round_trips_through_writer_path() {
        let dir = tempfile::tempdir().unwrap();
        crate::config::persist_locale(dir.path(), "zh-CN").unwrap();
        assert_eq!(
            locale_from_config_dir(dir.path()),
            Some("zh-CN".to_string()),
            "i18n must read the locale from the same file the Locale pane writes"
        );
    }

    #[test]
    fn locale_from_config_dir_none_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(locale_from_config_dir(dir.path()), None);
    }
}

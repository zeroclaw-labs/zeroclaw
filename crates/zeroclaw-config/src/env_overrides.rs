//! V0.8.0 env-var override mechanism.

use crate::schema::Config;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const PREFIX: &str = "ZEROCLAW_";
const SEP: &str = "__";
const OPENAI_STT_API_KEY_PATH: &str = "transcription.openai.api_key";
const MIGRATED_OPENAI_STT_API_KEY_PATH: &str =
    "/providers/connections/legacy.asr.section.openai/auth/api_key";

/// `[todotracker]` was a daemon schema section in v0.8.3 only; TodoWrite
/// display config now lives in ZeroCode's `zerocode-config.toml`. Removing the
/// schema section would make these previously valid env vars unresolved, and
/// an unresolved path is a hard error — so a working deployment would stop
/// starting after an upgrade. Recognized legacy fields are therefore accepted
/// and ignored (with a migration warning) instead of failing startup.
///
/// This is an exact allowlist: an unknown `ZEROCLAW_todotracker__*` field is
/// still a hard error, so genuine typos keep surfacing.
const LEGACY_TODOTRACKER_FIELDS: [&str; 5] = [
    "enabled",
    "enabled_at_start",
    "location",
    "width",
    "max_height",
];

/// True when `tail` names a recognized legacy `[todotracker]` field that must
/// no longer block daemon startup.
fn is_recognized_legacy_todotracker(tail: &str) -> bool {
    tail.strip_prefix("todotracker")
        .and_then(|rest| rest.strip_prefix(SEP))
        .is_some_and(|field| LEGACY_TODOTRACKER_FIELDS.contains(&field))
}

static NON_OVERRIDABLE_PATHS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| HashSet::from(["schema_version"]));

#[derive(Debug, Default, Clone)]
pub struct AppliedOverrides {
    pub paths: HashSet<String>,
    pub snapshots: HashMap<String, String>,
}

/// Apply every `ZEROCLAW_<lowercase>` env var to `config`. Returns the set of
/// dotted prop-paths that were overridden plus the pre-override raw values
/// for each. Hard-errors on any env var that doesn't resolve to a known
/// schema path or whose alias fails validation.
pub fn apply_env_overrides(config: &mut Config) -> Result<AppliedOverrides> {
    let mut entries: Vec<(String, String, String)> = std::env::vars()
        .filter_map(|(k, v)| {
            let tail = k.strip_prefix(PREFIX)?;
            (!tail.is_empty()
                && tail
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                || [
                    "providers__models__",
                    "providers__connections__",
                    "providers__model_presets__",
                    "providers__fallback__",
                ]
                .iter()
                .any(|prefix| tail.starts_with(prefix)))
            .then(|| (k.clone(), v, tail.to_string()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    // One admission-time source for snapshots, including several env names
    // that address the same field or create the same optional auth table.
    let registry_before = serde_json::to_value(&config.providers)?;
    let mut registry_staged = registry_before.clone();
    let mut paths: HashSet<String> = HashSet::with_capacity(entries.len());
    let mut snapshots: HashMap<String, String> = HashMap::with_capacity(entries.len());
    let mut registry_edits = Vec::new();
    for (env_name, value, tail) in entries {
        // Recognized legacy `[todotracker]` vars are accepted and ignored so an
        // upgrade cannot turn a previously working deployment into a daemon
        // that refuses to start. The value has no effect: TodoWrite display is
        // now owned by ZeroCode's `zerocode-config.toml`.
        if is_recognized_legacy_todotracker(&tail) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"env_var": env_name})),
                "ignoring removed [todotracker] env override; move this setting into zerocode-config.toml"
            );
            continue;
        }
        // A retired key has no schema property any more. Failing on it would
        // turn a deployment that set it into one that refuses to start, so
        // ignore it and say so, as the file migration does for the same key.
        let segments: Vec<&str> = tail.split(SEP).collect();
        if let Some(retired) = crate::migration::retired_key_covering(&segments) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"env_var": env_name})),
                &format!(
                    "ignoring env override for a retired config key: {}",
                    retired.reason
                )
            );
            config
                .migration_notices
                .push(crate::migration::MigrationNotice::IgnoredEnvOverride {
                    variable: env_name,
                    reason: retired.reason,
                });
            continue;
        }
        for (path, snapshot) in
            crate::migration::provider_inputs::prepare_memory_env_input(config, &tail)?
        {
            snapshots.entry(path.clone()).or_insert(snapshot);
            paths.insert(path);
        }
        let path = resolve_path(&tail, config)
            .with_context(|| format!("{env_name} did not resolve to a schema path"))?;
        let value = crate::migration::provider_inputs::legacy_env_value(
            config,
            &registry_staged,
            &tail,
            &value,
        )
        .with_context(|| format!("{env_name} did not resolve to a canonical override value"))?;
        if NON_OVERRIDABLE_PATHS.contains(path.as_str()) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"env_var": env_name, "path": path})),
                "env override rejected: field is not overridable"
            );
            anyhow::bail!("{env_name} -> {path}: this field is not overridable via env vars");
        }
        // Snapshot the pre-override raw value via TOML serde walk. Bypasses
        // `Config::get_prop`'s unconditional secret mask: secret fields on
        // `config` carry plaintext (post-`decrypt_secrets`), so the snapshot
        // captures the real value that should be restored at save time.
        let snapshot = if path.starts_with("/providers/") {
            crate::provider_registry::env_input::snapshot_document(&registry_before, &path)?
        } else {
            raw_value_for_path(config, &path).unwrap_or_default()
        };
        snapshots.entry(path.clone()).or_insert(snapshot);

        if path.starts_with("/providers/") {
            crate::provider_registry::env_input::stage(&mut registry_staged, &path, &value)?;
            registry_edits.push((path.clone(), value.clone(), env_name.clone()));
            Ok(())
        } else {
            config.set_prop(&path, &value)
        }
        .with_context(|| format!("{env_name} → {path}"))?;
        if Config::prop_is_secret(&path) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"path": path, "env_var": env_name})),
                "Secret applied from env override"
            );
        } else {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"path": path, "env_var": env_name})),
                "Env override applied"
            );
        }
        paths.insert(path);
    }
    if !registry_edits.is_empty() {
        let edits: Vec<_> = registry_edits
            .iter()
            .map(|(path, value, _)| (path.clone(), value.clone()))
            .collect();
        crate::provider_registry::env_input::set_many(config, &edits).with_context(|| {
            let names = registry_edits
                .iter()
                .map(|(_, _, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("registry environment overrides ({names})")
        })?;
    }

    // Keep the ecosystem-standard names as a narrow bridge into the canonical
    // typed config field. This runs after ZEROCLAW_<path> overrides, so the
    // schema-mirror value remains authoritative when both are set. Explicit
    // config (including a decrypted secret) wins because the bridge only fills
    // a missing or whitespace-only key.
    let has_openai_stt_key = config
        .transcription
        .openai
        .as_ref()
        .and_then(|openai| openai.api_key.as_deref())
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if config.transcription.openai.is_some()
        && !paths.contains(OPENAI_STT_API_KEY_PATH)
        && !has_openai_stt_key
        && let Some((env_name, value)) = ["TRANSCRIPTION_API_KEY", "OPENAI_API_KEY"]
            .into_iter()
            .find_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|value| (name, value.trim().to_string()))
                    .filter(|(_, value)| !value.is_empty())
            })
    {
        let snapshot = raw_value_for_path(config, OPENAI_STT_API_KEY_PATH).unwrap_or_default();
        snapshots
            .entry(OPENAI_STT_API_KEY_PATH.to_string())
            .or_insert(snapshot);
        if let Some(openai) = config.transcription.openai.as_mut() {
            openai.api_key = Some(value);
        }
        paths.insert(OPENAI_STT_API_KEY_PATH.to_string());
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "path": OPENAI_STT_API_KEY_PATH,
                    "env_var": env_name,
                })),
            "Secret applied from OpenAI STT environment bridge"
        );
    }

    // The legacy section has already been projected when loading a V4 file.
    // Keep the native aliases bound to that migrated connection only; an
    // unrelated OpenAI connection must never opt into ASR from ambient keys.
    let migrated_openai = MIGRATED_OPENAI_STT_API_KEY_PATH;
    if let Some(connection) = config
        .providers
        .connections
        .get("legacy.asr.section.openai")
        && !paths.contains(migrated_openai)
        && !connection
            .api_key()
            .is_some_and(|key| !key.trim().is_empty())
        && let Some((env_name, value)) = ["TRANSCRIPTION_API_KEY", "OPENAI_API_KEY"]
            .into_iter()
            .find_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|value| (name, value.trim().to_owned()))
                    .filter(|(_, value)| !value.is_empty())
            })
    {
        snapshots.entry(migrated_openai.into()).or_insert(
            crate::provider_registry::env_input::snapshot(config, migrated_openai)?,
        );
        crate::provider_registry::env_input::set_many(config, &[(migrated_openai.into(), value)])?;
        paths.insert(migrated_openai.into());
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"path": migrated_openai, "env_var": env_name})),
            "Secret applied from OpenAI STT environment bridge"
        );
    }

    if !paths.is_empty() {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"count": paths.len()})),
            "Applied env-var config overrides"
        );
    }
    config.env_overridden_paths.extend(paths.iter().cloned());
    for (path, snapshot) in snapshots {
        config
            .pre_override_snapshots
            .entry(path)
            .or_insert(snapshot);
    }
    crate::migration::provider_inputs::normalize(config)?;
    Ok(AppliedOverrides {
        paths: config.env_overridden_paths.clone(),
        snapshots: config.pre_override_snapshots.clone(),
    })
}

/// Walk an env-var tail against the schema. Map-keyed positions consume one
/// `__`-delimited alias token (which may contain single `_` per the alias
/// validator); everything else resolves via `prop_fields()` lookup.
fn resolve_path(tail: &str, config: &mut Config) -> Result<String> {
    // Preserve the released schema-mirror credential override after its V4
    // section has moved into a canonical connection. In particular, an
    // explicit empty value must suppress the native environment aliases.
    if tail == "transcription__openai__api_key"
        && config
            .providers
            .connections
            .contains_key("legacy.asr.section.openai")
    {
        return Ok(MIGRATED_OPENAI_STT_API_KEY_PATH.into());
    }
    if let Some(path) = crate::provider_registry::env_input::path(config, tail) {
        return Ok(path);
    }
    if let ["providers", "models", family, alias, ..] =
        tail.split(SEP).collect::<Vec<_>>().as_slice()
        && config
            .providers
            .models
            .canonical_model(&format!("{family}.{alias}").as_str().into())
            .is_some()
    {
        anyhow::bail!(
            "historical provider override is unsupported; use the canonical connection/model field"
        );
    }

    let mut sections = Config::map_key_sections();
    sections.sort_by_key(|s| std::cmp::Reverse(s.path.len()));
    for section in sections {
        let env_pfx: String = section.path.replace('.', SEP);
        let with_sep = format!("{env_pfx}{SEP}");
        let Some(rest) = tail.strip_prefix(&with_sep) else {
            continue;
        };
        let mut parts = rest.splitn(2, SEP);
        let alias = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"section": section.path, "tail": tail})),
                "env override path missing alias segment"
            );
            anyhow::Error::msg(format!("missing alias after `{}`", section.path))
        })?;
        let inner = parts.next().unwrap_or("");
        // Propagate the alias-validator's specific error so operators see
        // *why* their alias was rejected (leading underscore, uppercase, …)
        // instead of the generic "Unknown property" that would surface from
        // a downstream `set_prop` against a non-existent map key.
        config.create_map_key(&section.path, alias).map_err(|e| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "section": section.path,
                        "alias": alias,
                        "error": e,
                    })),
                "env override alias rejected by validator"
            );
            anyhow::Error::msg(format!(
                "invalid alias `{alias}` for `{}`: {e}",
                section.path
            ))
        })?;
        let path = if inner.is_empty() {
            format!("{}.{}", section.path, alias)
        } else {
            // Inner segments are `__`-separated snake-case field names — the
            // same casing the prop-path uses, so join them verbatim.
            let inner_path = inner.split(SEP).collect::<Vec<_>>().join(".");
            format!("{}.{}.{}", section.path, alias, inner_path)
        };
        return Ok(path);
    }

    // Non-map path: prop_fields() entries are dotted snake-case field
    // names. Convert to env-form (`.` → `__`) and compare.
    config
        .prop_fields()
        .into_iter()
        .find(|f| f.name.replace('.', SEP) == tail)
        .map(|f| f.name)
        .ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"tail": tail})),
                "env override path does not match any schema field"
            );
            anyhow::Error::msg(format!("no schema field has env-form `{tail}`"))
        })
}

/// Use the same longest matching alias as the setter. Resolve before
/// mutating the map so deleting a dotted name cannot reassign its references.
pub(crate) fn model_profile_field<'a>(
    source: &Config,
    path: &'a str,
) -> Option<(&'a str, &'a str, String)> {
    let profile = path.strip_prefix("providers.models.")?;
    let (family, _) = profile.split_once('.')?;
    let (alias, field) = crate::helpers::route_hashmap_path(
        profile,
        "",
        family,
        "",
        source.providers.models.aliases_of(family),
    )?;
    Some((family, alias, field))
}

pub(crate) fn raw_value_for_path(source: &Config, path: &str) -> Option<String> {
    if path.starts_with("/providers/") {
        return crate::provider_registry::env_input::snapshot(source, path).ok();
    }
    if let Some(rest) = path.strip_prefix("embedding_routes.") {
        // Route entries use a natural key, not a numeric TOML array index.
        // Match the configured key whole so dots in a hint retain their meaning.
        let (route, leaf) = source
            .embedding_routes
            .iter()
            .filter_map(|route| {
                rest.strip_prefix(&route.hint)
                    .and_then(|tail| tail.strip_prefix('.'))
                    .map(|leaf| (route, leaf))
            })
            .max_by_key(|(route, _)| route.hint.len())?;
        let document = serde_json::to_value(route).ok()?;
        let value = document.get(leaf)?;
        return Some(
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string()),
        );
    }
    if let Some((family, alias, field)) = model_profile_field(source, path) {
        let models = toml::Value::try_from(&source.providers.models).ok()?;
        return raw_table_value(models.get(family)?.get(alias)?, &field);
    }
    // Model routes serialize as an array, but their property paths use the
    // route hint. Match the same (possibly dotted) hint as the config setter.
    if path.starts_with("model_routes.") {
        let crate::helpers::VecRoute::Hit { index, inner_name } = crate::helpers::route_vec_path(
            path,
            "",
            "model_routes",
            "",
            source
                .model_routes
                .iter()
                .enumerate()
                .map(|(i, route)| (i, route.hint.as_str())),
        ) else {
            return None;
        };
        return raw_table_value(source.model_routes.get(index)?, &inner_name);
    }
    raw_table_value(source, path)
}

fn raw_table_value(source: &impl serde::Serialize, path: &str) -> Option<String> {
    let table = toml::Value::try_from(source).ok()?;
    let mut current: &toml::Value = &table;
    let mut rest = Some(path);
    while let Some(path) = rest {
        let tbl = current.as_table()?;
        // The setter keeps everything after a map such as `extra_headers` as
        // one key, dots included, so a value stored under the whole remainder
        // comes first. A table there is another entry whose name contains it.
        let (segment, tail) = match path.split_once('.') {
            Some((segment, tail)) if tbl.get(path).is_none_or(toml::Value::is_table) => {
                (segment, Some(tail))
            }
            _ => (path, None),
        };
        current = match tbl.get(segment) {
            Some(v) => v,
            None => tbl.get(&segment.replace('-', "_"))?,
        };
        rest = tail;
    }
    Some(match current {
        toml::Value::String(s) => s.clone(),
        // `set_prop` accepts raw strings for scalar fields, but structured
        // fields must be restored in the same JSON grammar used by the
        // override setter. TOML inline tables are not valid input there.
        other => serde_json::to_string(other).ok()?,
    })
}

pub fn mask_env_overrides_for_save(
    config_to_save: &mut Config,
    snapshots: &HashMap<String, String>,
) -> Result<()> {
    crate::provider_registry::env_input::restore(config_to_save, snapshots)?;
    for (path, value) in snapshots {
        if path.starts_with("/providers/") {
            continue;
        }
        // Input migration can replace route credentials and upstream IDs with
        // canonical model references. Restore the route collection atomically;
        // the property editor only supports individual natural-key entries.
        if path == "embedding_routes" {
            config_to_save.embedding_routes =
                serde_json::from_str(value).context("restore embedding bindings before save")?;
            continue;
        }
        config_to_save
            .set_prop(path, value)
            .with_context(|| format!("failed to restore env-overridden path {path} before save"))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn env_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multi_agent::MemoryGrant;
    use crate::schema::{AliasedAgentConfig, Config};

    struct EnvVarGuard(&'static str);
    impl EnvVarGuard {
        fn set(name: &'static str, value: &str) -> Self {
            // SAFETY: tests serialize on `env_test_lock()`.
            unsafe { std::env::set_var(name, value) };
            Self(name)
        }
    }
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: tests serialize on `env_test_lock()`.
            unsafe { std::env::remove_var(self.0) };
        }
    }

    struct EnvSnapshot(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl EnvSnapshot {
        fn clear(names: &[&'static str]) -> Self {
            let previous = names
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect();
            let snapshot = Self(previous);
            for name in names {
                // SAFETY: callers serialize on `env_test_lock()`.
                unsafe { std::env::remove_var(name) };
            }
            snapshot
        }

        fn set(&self, name: &'static str, value: &str) {
            // SAFETY: callers serialize on `env_test_lock()`.
            unsafe { std::env::set_var(name, value) };
        }
    }

    impl Drop for EnvSnapshot {
        fn drop(&mut self) {
            for (name, value) in &self.0 {
                // SAFETY: callers serialize on `env_test_lock()`.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn raw_profile_keys_match_every_typed_provider_family() {
        let mut config = Config::default();
        let families = crate::providers::ModelProviders::slot_names();
        for family in families {
            config
                .providers
                .models
                .ensure(family, "a.b")
                .unwrap()
                .api_key = Some("op://test/fixture/key".into());
        }
        let fields = config
            .prop_fields()
            .into_iter()
            .filter(|p| {
                p.is_secret
                    && p.name.starts_with("providers.models.")
                    && p.name.ends_with(".a.b.api_key")
            })
            .collect::<Vec<_>>();
        assert_eq!(fields.len(), families.len());
        for p in fields {
            assert_eq!(
                raw_value_for_path(&config, &p.name).as_deref(),
                Some("op://test/fixture/key"),
                "{}",
                p.name
            );
        }
    }

    #[test]
    fn raw_profile_values_use_the_same_dotted_alias_as_the_setter() {
        let mut config: Config = Config {
            providers: toml::from_str::<toml::Value>(
                r#"
[providers.models.anthropic.fable]
api_key = "op://test/short/key"

[providers.models.anthropic."fable.52"]
api_key = "op://test/long/key"

[providers.models.anthropic."fable.52".extra_headers]
"X-User.Name" = "op://test/long/header"
"#,
            )
            .unwrap()["providers"]
                .clone()
                .try_into()
                .unwrap(),
            ..Config::default()
        };

        let path = "providers.models.anthropic.fable.52.api_key";
        let header = "providers.models.anthropic.fable.52.extra_headers.X-User.Name";
        assert_eq!(
            raw_value_for_path(&config, path).as_deref(),
            Some("op://test/long/key")
        );
        assert_eq!(
            raw_value_for_path(&config, header).as_deref(),
            Some("op://test/long/header")
        );
        config.set_prop(path, "replacement").unwrap();
        assert_eq!(
            raw_value_for_path(&config, path).as_deref(),
            Some("replacement")
        );
        assert_eq!(
            raw_value_for_path(&config, "providers.models.anthropic.fable.api_key").as_deref(),
            Some("op://test/short/key")
        );
    }

    #[test]
    fn a_raw_value_is_read_from_the_entry_the_setter_writes() {
        let config: Config = Config {
            providers: toml::from_str::<toml::Value>(
                r#"
[providers.models.custom.a]
api_key = "key-a"
provider_extra = { nested = "kept" }

[providers.models.custom.a.extra_headers]
"X-Foo" = "plain"
"X-Foo.bar" = "dotted"

[providers.models.custom."a.api_key"]
api_key = "key-b"
"#,
            )
            .unwrap()["providers"]
                .clone()
                .try_into()
                .unwrap(),
            ..Config::default()
        };

        let read =
            |path: &str| raw_value_for_path(&config, &format!("providers.models.custom.{path}"));

        assert_eq!(read("a.extra_headers.X-Foo").as_deref(), Some("plain"));
        assert_eq!(read("a.extra_headers.X-Foo.bar").as_deref(), Some("dotted"));
        assert_eq!(read("a.extra_headers.X-Foo.other"), None);
        assert_eq!(
            read("a.provider_extra").as_deref(),
            Some(r#"{"nested":"kept"}"#)
        );
        // Another profile whose name contains the path is a different entry.
        assert_eq!(read("a.api_key").as_deref(), Some("key-a"));
    }

    #[tokio::test]
    async fn provider_editor_promotes_override_snapshots_without_persisting_env_secrets() {
        let _guard = super::env_test_lock().await;
        let _key = EnvVarGuard::set(
            "ZEROCLAW_providers__models__openai__default__api_key",
            "env-only-secret",
        );
        let mut config = Config::default();
        let entry = config.providers.models.ensure("openai", "default").unwrap();
        entry.model = Some("wire-model".into());
        entry.api_key = Some("original-file-key".into());
        let applied = apply_env_overrides(&mut config).unwrap();
        config.env_overridden_paths = applied.paths;
        config.pre_override_snapshots = applied.snapshots;
        crate::provider_registry::editor::update(&mut config, |_| Ok(())).unwrap();
        assert!(config.providers.models.openai.is_empty());
        assert!(
            config
                .prop_is_env_overridden("providers.connections.legacy.openai.default.auth.api_key")
        );
        let snapshots = config.pre_override_snapshots.clone();
        mask_env_overrides_for_save(&mut config, &snapshots).unwrap();
        assert!(
            config.providers.models.openai.is_empty(),
            "save must not recreate the retired input"
        );
        let registry = config.provider_registry().unwrap();
        let model = registry.resolve_chat(&"openai.default".into()).unwrap();
        assert_eq!(
            model.selection.connection.api_key(),
            Some("original-file-key")
        );
        assert!(
            !serde_json::to_string(&config.providers)
                .unwrap()
                .contains("env-only-secret")
        );
    }

    #[tokio::test]
    async fn canonical_and_legacy_env_names_restore_one_original_snapshot() {
        let _guard = super::env_test_lock().await;
        let _legacy = EnvVarGuard::set(
            "ZEROCLAW_providers__models__openai__default__api_key",
            "legacy-env-key",
        );
        let _canonical = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gateway.Prod__auth__api_key",
            "canonical-env-key",
        );
        let _mode = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gateway.Prod__auth__mode",
            "api_key",
        );
        let _temperature = EnvVarGuard::set(
            "ZEROCLAW_providers__models__openai.default__options__temperature",
            "null",
        );
        let mut config = Config {
            providers: serde_json::from_value(serde_json::json!({
                "connections": {"gateway.Prod": {"kind": "custom", "uri": "https://example.invalid/v1"}},
                "models": {"openai.default": {"capability": "chat", "provider": "gateway.Prod", "model": "wire-model"}},
            })).unwrap(),
            ..Config::default()
        };
        let original = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        let registry = config.provider_registry().unwrap();
        assert_eq!(
            registry.connections["gateway.Prod"].api_key(),
            Some("legacy-env-key")
        );
        assert_eq!(
            applied.snapshots.len(),
            3,
            "two env names address one credential"
        );
        assert!(matches!(
            registry
                .resolve_chat(&"openai.default".into())
                .unwrap()
                .options
                .temperature,
            Some(crate::provider_registry::Override::Clear)
        ));
        // A concurrent, unrelated edit survives masking. Neither env secret
        // nor an auth container created by env is persisted.
        crate::provider_registry::env_input::set(
            &mut config,
            "/providers/connections/gateway.Prod/uri",
            "https://updated.invalid/v1",
            false,
        )
        .unwrap();
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        let mut expected = original;
        expected["connections"]["gateway.Prod"]["uri"] = "https://updated.invalid/v1".into();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), expected);
    }

    #[tokio::test]
    async fn walker_resolves_typed_family_alias_default() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set(
            "ZEROCLAW_providers__models__anthropic__default__api_key",
            "sk-ant-fixture",
        );

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(
            applied
                .paths
                .contains("/providers/connections/legacy.anthropic.default/auth/api_key"),
            "kebab-translated path should be recorded: {:?}",
            applied.paths,
        );
        // Secret field round-trips through set_prop into the typed alias.
        assert_eq!(
            config
                .providers
                .connections
                .get("legacy.anthropic.default")
                .and_then(|connection| connection.api_key()),
            Some("sk-ant-fixture"),
        );
    }

    #[tokio::test]
    async fn historical_driver_and_nested_model_env_names_target_loaded_canonical_fields() {
        let _guard = super::env_test_lock().await;
        let _driver = EnvVarGuard::set(
            "ZEROCLAW_providers__models__grok_cli__work__max_acp_stdout_bytes",
            "8388608",
        );
        let _model = EnvVarGuard::set(
            "ZEROCLAW_providers__models__grok_cli__work__models__fast.v2__temperature",
            "0.25",
        );
        let mut config: Config = toml::from_str(
            r#"
[providers.models.grok_cli.work]
model = "base-model"
working_directory = "/fixture/workspace"
max_acp_stdout_bytes = 1048576
[providers.models.grok_cli.work.models."fast.v2"]
id = "nested-model"
temperature = 0.5
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        let after = serde_json::to_value(&config.providers).unwrap();
        assert_eq!(
            after["connections"]["legacy.grok_cli.work"]["api"]["chat"]["max_acp_stdout_bytes"],
            8_388_608
        );
        assert_eq!(
            after["models"]["grok_cli.work.fast.v2"]["options"]["temperature"],
            0.25
        );
        assert!(config.providers.models.iter_entries().next().is_none());
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), before);
    }

    #[tokio::test]
    async fn historical_oauth_env_preserves_the_loaded_client_and_restores_auth_before_save() {
        let _guard = super::env_test_lock().await;
        let _secret = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini__work__oauth_client_secret",
            "env-client-secret",
        );
        let mut config: Config = toml::from_str(
            r#"
[providers.models.gemini.work]
model = "gemini-test"
oauth_client_id = "original-client"
oauth_client_secret = "original-secret"
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        assert_eq!(
            config
                .gemini_oauth_client_credentials("gemini.work")
                .unwrap(),
            Some(("original-client".into(), "env-client-secret".into()))
        );
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), before);
    }

    #[tokio::test]
    async fn historical_oauth_pair_composes_before_registry_admission() {
        let _guard = super::env_test_lock().await;
        let _client = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini__work__oauth_client_id",
            "env-client",
        );
        let _secret = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini__work__oauth_client_secret",
            "env-client-secret",
        );
        let mut config: Config = toml::from_str(
            r#"
[providers.models.gemini.work]
model = "gemini-test"
oauth_client_id = "original-client"
oauth_client_secret = "original-secret"
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        assert_eq!(
            config
                .gemini_oauth_client_credentials("gemini.work")
                .unwrap(),
            Some(("env-client".into(), "env-client-secret".into()))
        );
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), before);
    }

    #[tokio::test]
    async fn mixed_auth_env_names_preserve_json_looking_keys() {
        let _guard = super::env_test_lock().await;
        let _key = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gemini__auth__api_key",
            "123",
        );
        let _mode = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini__work__auth_mode",
            "api_key",
        );
        let mut config: Config = toml::from_str(
            r#"
[providers.connections.gemini]
kind = "gemini"
[providers.models."gemini.work"]
capability = "chat"
provider = "gemini"
model = "gemini-test"
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        assert_eq!(
            config.providers.connections["gemini"].api_key(),
            Some("123")
        );
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), before);
    }

    #[tokio::test]
    async fn mixed_oauth_env_names_preserve_a_numeric_client_secret() {
        let _guard = super::env_test_lock().await;
        let _secret = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gemini__auth__client_secret",
            "123",
        );
        let _mode = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gemini__auth__mode",
            "oauth",
        );
        let _client = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini__work__oauth_client_id",
            "env-client",
        );
        let mut config: Config = toml::from_str(
            r#"
[providers.connections.gemini]
kind = "gemini"
[providers.models."gemini.work"]
capability = "chat"
provider = "gemini"
model = "gemini-test"
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        assert_eq!(
            config
                .gemini_oauth_client_credentials("gemini.work")
                .unwrap(),
            Some(("env-client".into(), "123".into()))
        );
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), before);
    }

    #[tokio::test]
    async fn mixed_oauth_replacement_keeps_numeric_model_options() {
        let _guard = super::env_test_lock().await;
        let _mode = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gemini__auth__mode",
            "oauth",
        );
        let _client = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini__work__oauth_client_id",
            "env-client",
        );
        let _temperature = EnvVarGuard::set(
            "ZEROCLAW_providers__models__gemini.work__options__temperature",
            "0.25",
        );
        let mut config: Config = toml::from_str(
            r#"
[providers.connections.gemini]
kind = "gemini"
auth = {mode = "api_key", api_key = "original-key"}
[providers.models."gemini.work"]
capability = "chat"
provider = "gemini"
model = "gemini-test"
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config.providers).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        let document = serde_json::to_value(&config.providers).unwrap();
        assert_eq!(document["connections"]["gemini"]["auth"]["mode"], "oauth");
        assert!(
            document["connections"]["gemini"]["auth"]
                .get("api_key")
                .is_none()
        );
        assert_eq!(
            document["models"]["gemini.work"]["options"]["temperature"],
            serde_json::json!(0.25)
        );
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config.providers).unwrap(), before);
    }

    #[tokio::test]
    async fn historical_memory_env_overrides_rematerialize_a_loaded_model_without_persisting_it() {
        let _guard = super::env_test_lock().await;
        let _model = EnvVarGuard::set("ZEROCLAW_memory__embedding_model", "env-embedding");
        let _dims = EnvVarGuard::set("ZEROCLAW_memory__embedding_dimensions", "768");
        let mut config: Config = toml::from_str(
            r#"
[providers.connections.shared]
kind = "openai"
auth = {mode="api_key", api_key="original-key"}
[providers.models."embedding.main"]
capability="embedding"
provider="shared"
model="original-embedding"
metadata={dimensions=384}
[memory]
embedding_model_ref="embedding.main"
"#,
        )
        .unwrap();
        let before = serde_json::to_value(&config).unwrap();
        let applied = apply_env_overrides(&mut config).unwrap();
        let registry = config.provider_registry().unwrap();
        let selected = registry
            .resolve_embedding(&config.memory.embedding_model_ref.as_deref().unwrap().into())
            .unwrap();
        assert_eq!(selected.model, "env-embedding");
        assert_eq!(selected.dimensions, Some(768));
        assert_eq!(
            registry
                .resolve_embedding(&"embedding.main".into())
                .unwrap()
                .model,
            "original-embedding"
        );
        mask_env_overrides_for_save(&mut config, &applied.snapshots).unwrap();
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
    }

    #[tokio::test]
    async fn walker_resolves_web_search_perplexity_api_key() {
        let _guard = super::env_test_lock().await;
        const NAME: &str = "ZEROCLAW_web_search__perplexity_api_key";
        let env = EnvSnapshot::clear(&[NAME]);
        env.set(NAME, "env-key");
        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        assert!(applied.paths.contains("web_search.perplexity_api_key"));
        assert_eq!(
            config.web_search.perplexity_api_key.as_deref(),
            Some("env-key")
        );

        // A blank value stays a recorded override with no key.
        env.set(NAME, "");
        let mut config = Config::default();
        config.web_search.perplexity_api_key = Some("stored-key".to_string());
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        assert!(applied.paths.contains("web_search.perplexity_api_key"));
        assert_eq!(config.web_search.perplexity_api_key, None);
    }

    #[tokio::test]
    async fn walker_resolves_grok_cli_stdout_limit() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set(
            "ZEROCLAW_providers__models__grok_cli__default__max_acp_stdout_bytes",
            "8388608",
        );

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(applied.paths.contains(
            "/providers/connections/legacy.grok_cli.default/api/chat/max_acp_stdout_bytes"
        ),);
        assert_eq!(
            serde_json::to_value(&config.providers).unwrap()["connections"]["legacy.grok_cli.default"]
                ["api"]["chat"]["max_acp_stdout_bytes"],
            8_388_608
        );
    }

    #[tokio::test]
    async fn walker_accepts_alias_with_underscore() {
        let _guard = super::env_test_lock().await;
        let _v1 = EnvVarGuard::set(
            "ZEROCLAW_providers__models__openrouter__prod_v2__api_key",
            "sk-or-fixture",
        );
        let _v2 = EnvVarGuard::set(
            "ZEROCLAW_providers__models__openrouter__prod_v2__model",
            "anthropic/claude-sonnet-4-6",
        );

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(
            applied
                .paths
                .contains("/providers/connections/legacy.openrouter.prod_v2/auth/api_key"),
        );
        assert!(
            applied
                .paths
                .contains("/providers/models/openrouter.prod_v2/model"),
        );
        let entry = &config.providers.connections["legacy.openrouter.prod_v2"];
        assert_eq!(entry.api_key(), Some("sk-or-fixture"));
        assert_eq!(
            config.resolve_model_id("openrouter.prod_v2").as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
    }

    #[tokio::test]
    async fn walker_preserves_legacy_memory_grant_input_and_mixed_json() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set(
            "ZEROCLAW_agents__alpha__workspace__read_memory_from",
            r#"["beta", {"agent":"gamma", "categories":["facts"]}]"#,
        );

        let mut config = Config::default();
        config
            .agents
            .insert("alpha".into(), AliasedAgentConfig::default());
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(
            applied
                .paths
                .contains("agents.alpha.workspace.read_memory_from")
        );
        let grants = &config.agents["alpha"].workspace.read_memory_from;
        assert_eq!(grants.len(), 2);
        assert!(matches!(grants[0], MemoryGrant::Agent(_)));
        assert_eq!(grants[1].as_str(), "gamma");
        assert_eq!(
            grants[1].categories(),
            Some(["facts".to_string()].as_slice())
        );
    }

    #[tokio::test]
    async fn walker_resolves_non_map_gateway_path() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set("ZEROCLAW_gateway__request_timeout_secs", "120");

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(applied.paths.contains("gateway.request_timeout_secs"));
        assert_eq!(config.gateway.request_timeout_secs, 120);
    }

    #[tokio::test]
    async fn registry_auth_overrides_are_decoded_after_the_whole_batch() {
        let _guard = super::env_test_lock().await;
        let _mode = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gemini__auth__mode",
            "oauth",
        );
        let _secret = EnvVarGuard::set(
            "ZEROCLAW_providers__connections__gemini__auth__client_secret",
            "client-secret",
        );
        let mut config = Config {
            providers: serde_json::from_value(serde_json::json!({
                "connections": {"gemini": {"kind": "gemini"}},
                "models": {}
            }))
            .unwrap(),
            ..Config::default()
        };

        apply_env_overrides(&mut config).expect("compound OAuth overrides must be atomic");
        let connection = serde_json::to_value(&config.providers.connections["gemini"]).unwrap();
        assert_eq!(connection["auth"]["mode"], "oauth");
        assert_eq!(connection["auth"]["client_secret"], "client-secret");
    }

    #[tokio::test]
    async fn walker_resolves_sandbox_policy_leaf_under_a_risk_profile_alias() {
        // The canonical sandbox fields must be reachable from the same public
        // surfaces as every other config leaf. This resolves through the
        // `risk_profiles` map-key section into the nested `sandbox_policy`
        // struct, which only works while that field carries `#[nested]`.
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set(
            "ZEROCLAW_risk_profiles__default__sandbox_policy__deny_read",
            "/etc/shadow",
        );

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(
            applied
                .paths
                .contains("risk_profiles.default.sandbox_policy.deny_read"),
            "sandbox_policy leaf must resolve as an env-overridable path: {:?}",
            applied.paths,
        );
        assert_eq!(
            config.risk_profiles["default"].sandbox_policy.deny_read,
            Some(vec!["/etc/shadow".to_string()]),
        );
    }

    #[tokio::test]
    async fn walker_rejects_unknown_path() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set("ZEROCLAW_no__such__field", "x");

        let mut config = Config::default();
        let err = apply_env_overrides(&mut config).expect_err("must hard-error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("ZEROCLAW_no__such__field") && msg.contains("did not resolve"),
            "error must name the env var and the failure: {msg}",
        );
    }

    #[tokio::test]
    async fn walker_propagates_alias_validator_error() {
        let _guard = super::env_test_lock().await;
        // `_invalid` starts with `_`, which the alias validator rejects.
        // The walker's tail filter accepts `[a-z0-9_]+` so this gets past
        // the prefilter, and the failure must surface as the validator's
        // specific message — not a generic "Unknown property".
        let _v = EnvVarGuard::set(
            "ZEROCLAW_providers__models__anthropic___invalid__api_key",
            "x",
        );

        let mut config = Config::default();
        let err = apply_env_overrides(&mut config).expect_err("must hard-error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("invalid alias") && msg.contains("_invalid"),
            "error must surface the alias validator's message: {msg}",
        );
    }

    #[tokio::test]
    async fn mask_restores_pre_override_snapshot_for_non_secret() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set("ZEROCLAW_gateway__request_timeout_secs", "999");

        let mut config = Config::default();
        let original_timeout = config.gateway.request_timeout_secs;
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        assert_eq!(config.gateway.request_timeout_secs, 999);

        let mut to_save = config.clone();
        mask_env_overrides_for_save(&mut to_save, &applied.snapshots).expect("mask succeeds");
        assert_eq!(
            to_save.gateway.request_timeout_secs, original_timeout,
            "non-secret path resets to pre-override snapshot",
        );
        // In-memory config is unchanged — env value still effective for the
        // running process.
        assert_eq!(config.gateway.request_timeout_secs, 999);
    }

    #[tokio::test]
    async fn mask_restores_pre_override_plaintext_for_secret() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set(
            "ZEROCLAW_providers__models__anthropic__default__api_key",
            "sk-ant-from-env",
        );

        // Pre-existing alias with a real plaintext credential (the state
        // after `Config::load_or_init` calls `decrypt_secrets`).
        let mut config = Config::default();
        config
            .providers
            .models
            .ensure("anthropic", "default")
            .expect("typed slot")
            .api_key = Some("sk-ant-on-disk".to_string());

        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        assert!(
            applied
                .paths
                .contains("/providers/connections/legacy.anthropic.default/auth/api_key"),
        );
        // Env value is live in memory.
        assert_eq!(
            config
                .providers
                .connections
                .get("legacy.anthropic.default")
                .and_then(|connection| connection.api_key()),
            Some("sk-ant-from-env"),
        );

        // Save-bound clone restores the pre-override plaintext, NOT the
        // display mask. This is the regression bar for the data-loss bug
        // identified inreview.
        let mut to_save = config.clone();
        mask_env_overrides_for_save(&mut to_save, &applied.snapshots).expect("mask succeeds");
        assert_eq!(
            to_save
                .providers
                .connections
                .get("legacy.anthropic.default")
                .and_then(|connection| connection.api_key()),
            Some("sk-ant-on-disk"),
            "secret resets to pre-override plaintext (not the `**** (encrypted)` mask)",
        );
        assert_ne!(
            to_save
                .providers
                .connections
                .get("legacy.anthropic.default")
                .and_then(|connection| connection.api_key()),
            Some("**** (encrypted)"),
            "must not corrupt the field with the display mask",
        );
    }

    #[tokio::test]
    async fn mask_restores_structured_memory_grant_snapshot() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set(
            "ZEROCLAW_agents__alpha__workspace__read_memory_from",
            "beta",
        );

        let mut config = Config::default();
        for alias in ["alpha", "beta", "gamma"] {
            config
                .agents
                .insert(alias.to_string(), AliasedAgentConfig::default());
        }
        config
            .agents
            .get_mut("alpha")
            .expect("alpha agent")
            .workspace
            .read_memory_from = vec![MemoryGrant::Scoped {
            agent: crate::multi_agent::AgentAlias::new("gamma"),
            categories: Some(vec!["facts".to_string()]),
        }];

        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        let path = "agents.alpha.workspace.read_memory_from";
        assert!(applied.snapshots[path].starts_with('['));

        let mut to_save = config.clone();
        mask_env_overrides_for_save(&mut to_save, &applied.snapshots)
            .expect("structured snapshot restores");
        assert_eq!(
            to_save.agents["alpha"].workspace.read_memory_from,
            vec![MemoryGrant::Scoped {
                agent: crate::multi_agent::AgentAlias::new("gamma"),
                categories: Some(vec!["facts".to_string()]),
            }]
        );
    }

    #[tokio::test]
    async fn schema_version_override_rejected() {
        let _guard = super::env_test_lock().await;
        let _v = EnvVarGuard::set("ZEROCLAW_schema_version", "99");

        let mut config = Config::default();
        let err = apply_env_overrides(&mut config).expect_err("must hard-error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("schema_version") && msg.contains("not overridable"),
            "error must name the path and the reason: {msg}",
        );
    }
    // ── Legacy `[todotracker]` compatibility ────────────────────────────────
    //
    // The section moved out of the daemon schema into ZeroCode's
    // `zerocode-config.toml`. Recognized legacy env vars must not become
    // unresolved paths, because an unresolved path is fatal and would stop a
    // previously working daemon from starting after an upgrade.

    #[tokio::test]
    async fn recognized_legacy_todotracker_env_does_not_block_startup() {
        let _guard = super::env_test_lock().await;
        let _a = EnvVarGuard::set("ZEROCLAW_todotracker__enabled", "false");
        let _b = EnvVarGuard::set("ZEROCLAW_todotracker__enabled_at_start", "true");
        let _c = EnvVarGuard::set("ZEROCLAW_todotracker__location", "left");
        let _d = EnvVarGuard::set("ZEROCLAW_todotracker__width", "40");
        let _e = EnvVarGuard::set("ZEROCLAW_todotracker__max_height", "8");

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config)
            .expect("recognized legacy todotracker vars must not fail daemon startup");

        // Accepted-and-ignored: no schema path is touched by these vars.
        assert!(
            !applied.paths.iter().any(|p| p.starts_with("todotracker")),
            "legacy vars must not resolve to a schema path: {:?}",
            applied.paths,
        );
    }

    #[tokio::test]
    async fn unknown_legacy_todotracker_field_still_errors() {
        let _guard = super::env_test_lock().await;
        // Not on the exact allowlist: a typo must still surface loudly rather
        // than being silently swallowed by the compatibility shim.
        let _v = EnvVarGuard::set("ZEROCLAW_todotracker__wdith", "40");

        let mut config = Config::default();
        let err = apply_env_overrides(&mut config).expect_err("unknown field must hard-error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("ZEROCLAW_todotracker__wdith") && msg.contains("did not resolve"),
            "error must name the env var and the failure: {msg}",
        );
    }

    #[tokio::test]
    async fn legacy_shim_does_not_shadow_other_sections() {
        let _guard = super::env_test_lock().await;
        // A section that merely *starts with* the legacy name must not be
        // captured by the allowlist prefix check.
        let _v = EnvVarGuard::set("ZEROCLAW_todotracker_extra__enabled", "false");

        let mut config = Config::default();
        let err = apply_env_overrides(&mut config).expect_err("must hard-error");
        assert!(format!("{err:#}").contains("did not resolve"));
    }

    /// A deployment that sets a key since retired keeps starting: the
    /// variable is ignored with a notice instead of failing as unknown.
    #[tokio::test]
    async fn an_env_override_for_a_retired_key_is_ignored_not_fatal() {
        let _lock = env_test_lock().await;
        let _var = EnvVarGuard::set(
            "ZEROCLAW_runtime_profiles__fast__context_compression__summary_model",
            "haiku",
        );
        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("a retired key does not fail");
        assert!(applied.paths.is_empty());
        assert!(config.migration_notices.iter().any(|notice| matches!(
            notice,
            crate::migration::MigrationNotice::IgnoredEnvOverride { variable, .. }
                if variable == "ZEROCLAW_runtime_profiles__fast__context_compression__summary_model"
        )));
        assert!(
            config
                .migration_notices
                .iter()
                .all(|notice| !notice.changes_file()),
            "an ignored variable is not a change to write"
        );
    }

    fn openai_stt_key(config: &Config) -> Option<String> {
        let registry = config.provider_registry().expect("canonical registry");
        registry
            .resolve_asr(&"asr.openai".into())
            .expect("migrated ASR model")
            .selection
            .connection
            .api_key()
            .map(str::to_owned)
    }

    #[tokio::test]
    async fn an_env_override_for_a_retired_voice_duplex_channel_is_ignored() {
        let _lock = env_test_lock().await;
        let _var = EnvVarGuard::set("ZEROCLAW_channels__voice_duplex__default__enabled", "true");
        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("a retired key does not fail");
        assert!(applied.paths.is_empty());
        assert!(config.migration_notices.iter().any(|notice| matches!(
            notice,
            crate::migration::MigrationNotice::IgnoredEnvOverride { variable, .. }
                if variable == "ZEROCLAW_channels__voice_duplex__default__enabled"
        )));
    }

    #[tokio::test]
    async fn openai_stt_environment_does_not_enable_an_absent_provider() {
        let _guard = super::env_test_lock().await;
        let env = EnvSnapshot::clear(&[
            "TRANSCRIPTION_API_KEY",
            "OPENAI_API_KEY",
            "ZEROCLAW_transcription__openai__api_key",
        ]);
        env.set("TRANSCRIPTION_API_KEY", "transcription-key");
        env.set("OPENAI_API_KEY", "openai-key");

        let mut config = Config::default();
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");

        assert!(
            config.transcription.openai.is_none(),
            "ecosystem aliases must not enable a provider that was not configured",
        );
        assert!(
            !applied.paths.contains(OPENAI_STT_API_KEY_PATH),
            "an unused environment alias must not be reported as an applied override",
        );
    }

    #[tokio::test]
    async fn openai_stt_environment_bridge_uses_config_precedence_and_fills_existing_table() {
        let _guard = super::env_test_lock().await;
        let env = EnvSnapshot::clear(&[
            "TRANSCRIPTION_API_KEY",
            "OPENAI_API_KEY",
            "ZEROCLAW_transcription__openai__api_key",
        ]);
        env.set("TRANSCRIPTION_API_KEY", "  transcription-key  ");
        env.set("OPENAI_API_KEY", "openai-key");

        let mut configured = Config::default();
        configured.transcription.openai = Some(crate::schema::OpenAiSttConfig {
            api_key: Some("configured-key".to_string()),
            model: "whisper-1".to_string(),
        });
        let configured_overrides = apply_env_overrides(&mut configured).expect("apply succeeds");
        assert_eq!(
            openai_stt_key(&configured).as_deref(),
            Some("configured-key"),
            "an explicit config credential must beat ecosystem env vars",
        );
        assert!(
            !configured_overrides
                .paths
                .contains(MIGRATED_OPENAI_STT_API_KEY_PATH)
        );

        let mut existing_table = Config::default();
        existing_table.transcription.openai = Some(crate::schema::OpenAiSttConfig {
            api_key: None,
            model: "custom-whisper-model".to_string(),
        });
        let applied = apply_env_overrides(&mut existing_table).expect("apply succeeds");
        assert_eq!(
            openai_stt_key(&existing_table).as_deref(),
            Some("transcription-key")
        );
        assert_eq!(
            existing_table
                .provider_registry()
                .unwrap()
                .resolve_asr(&"asr.openai".into())
                .unwrap()
                .selection
                .model
                .upstream_model(),
            Some("custom-whisper-model")
        );
        assert!(
            applied
                .paths
                .iter()
                .any(|path| MIGRATED_OPENAI_STT_API_KEY_PATH.starts_with(path))
        );
        assert!(crate::schema::OpenAiSttConfig::prop_is_secret(
            OPENAI_STT_API_KEY_PATH
        ));
    }

    #[tokio::test]
    async fn openai_stt_bridge_falls_back_to_openai_key_and_masks_existing_table() {
        let _guard = super::env_test_lock().await;
        let env = EnvSnapshot::clear(&[
            "TRANSCRIPTION_API_KEY",
            "OPENAI_API_KEY",
            "ZEROCLAW_transcription__openai__api_key",
        ]);
        env.set("TRANSCRIPTION_API_KEY", "  ");
        env.set("OPENAI_API_KEY", "  openai-key  ");

        let mut config = Config::default();
        config.transcription.openai = Some(crate::schema::OpenAiSttConfig {
            api_key: None,
            model: "whisper-1".to_string(),
        });
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        assert_eq!(openai_stt_key(&config).as_deref(), Some("openai-key"),);
        assert!(
            applied
                .paths
                .iter()
                .any(|path| MIGRATED_OPENAI_STT_API_KEY_PATH.starts_with(path))
        );

        let mut to_save = config.clone();
        mask_env_overrides_for_save(&mut to_save, &applied.snapshots).expect("mask succeeds");
        assert!(
            openai_stt_key(&to_save).is_none(),
            "saving must restore the migrated connection's missing key",
        );
        assert!(
            !toml::to_string(&to_save)
                .expect("serialize config")
                .contains("openai-key"),
            "the environment credential must not be serialized",
        );
    }

    #[tokio::test]
    async fn openai_stt_bridge_does_not_persist_an_environment_key() {
        let _guard = super::env_test_lock().await;
        let env = EnvSnapshot::clear(&[
            "TRANSCRIPTION_API_KEY",
            "OPENAI_API_KEY",
            "ZEROCLAW_transcription__openai__api_key",
        ]);
        env.set("TRANSCRIPTION_API_KEY", "bridge-only-fixture");

        let directory = tempfile::tempdir().expect("temporary config directory");
        let config_path = directory.path().join("config.toml");
        let mut config = Config {
            config_path: config_path.clone(),
            data_dir: directory.path().join("data"),
            ..Config::default()
        };
        config.transcription.enabled = true;
        config.transcription.openai = Some(crate::schema::OpenAiSttConfig {
            api_key: None,
            model: "whisper-1".to_string(),
        });
        crate::migration::provider_inputs::normalize(&mut config)
            .expect("project the legacy input before saving current config");
        config.save().await.expect("write the pre-bridge config");
        config.loaded_from = Some(config_path.clone());

        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        config.env_overridden_paths = applied.paths;
        config.pre_override_snapshots = applied.snapshots;
        config
            .set_prop_persistent("gateway.request_timeout_secs", "91")
            .expect("mark an unrelated config edit dirty");
        config.save().await.expect("save the unrelated config edit");

        let contents = std::fs::read_to_string(&config_path).expect("saved config exists");
        assert!(
            contents.contains("legacy.asr.section.openai"),
            "the explicitly configured provider section must remain durable: {contents}",
        );
        assert!(
            !contents.contains("bridge-only-fixture"),
            "the bridged credential must not be serialized",
        );
        let reloaded = crate::migration::migrate_to_current(&contents)
            .expect("saved config can be loaded again");
        let registry = reloaded.provider_registry().expect("canonical registry");
        let openai = registry
            .resolve_asr(&"asr.openai".into())
            .expect("the migrated provider remains enabled");
        assert!(openai.selection.connection.api_key().is_none());
        assert_eq!(openai.selection.model.upstream_model(), Some("whisper-1"));
        assert_eq!(reloaded.gateway.request_timeout_secs, 91);
    }

    #[tokio::test]
    async fn schema_mirror_openai_stt_key_beats_native_bridge() {
        let _guard = super::env_test_lock().await;
        let env = EnvSnapshot::clear(&[
            "TRANSCRIPTION_API_KEY",
            "OPENAI_API_KEY",
            "ZEROCLAW_transcription__openai__api_key",
        ]);
        env.set("TRANSCRIPTION_API_KEY", "transcription-key");
        env.set("OPENAI_API_KEY", "openai-key");
        env.set("ZEROCLAW_transcription__openai__api_key", "zeroclaw-key");

        let mut config = Config::default();
        config.transcription.openai = Some(crate::schema::OpenAiSttConfig::default());
        let applied = apply_env_overrides(&mut config).expect("apply succeeds");
        assert_eq!(openai_stt_key(&config).as_deref(), Some("zeroclaw-key"),);
        assert!(
            applied
                .paths
                .iter()
                .any(|path| MIGRATED_OPENAI_STT_API_KEY_PATH.starts_with(path))
        );

        env.set("ZEROCLAW_transcription__openai__api_key", "");
        let mut explicitly_cleared = Config::default();
        explicitly_cleared.transcription.openai = Some(crate::schema::OpenAiSttConfig::default());
        let cleared = apply_env_overrides(&mut explicitly_cleared).expect("apply succeeds");
        assert!(
            openai_stt_key(&explicitly_cleared).is_none(),
            "an explicit empty schema-mirror value must not be refilled by native aliases",
        );
        assert!(
            cleared.paths.is_empty()
                || cleared
                    .paths
                    .iter()
                    .any(|path| MIGRATED_OPENAI_STT_API_KEY_PATH.starts_with(path))
        );
    }

    #[tokio::test]
    async fn migrated_openai_stt_schema_mirror_key_beats_native_bridge_including_clear() {
        let _guard = super::env_test_lock().await;
        let env = EnvSnapshot::clear(&[
            "TRANSCRIPTION_API_KEY",
            "OPENAI_API_KEY",
            "ZEROCLAW_transcription__openai__api_key",
        ]);
        env.set("TRANSCRIPTION_API_KEY", "native-fixture");
        let config = crate::migration::migrate_to_current(
            "schema_version = 4\n[transcription.openai]\nmodel = 'whisper-1'\n",
        )
        .unwrap();
        for (value, expected) in [("schema-fixture", Some("schema-fixture")), ("", None)] {
            env.set("ZEROCLAW_transcription__openai__api_key", value);
            let mut candidate = config.clone();
            let applied = apply_env_overrides(&mut candidate).unwrap();
            let registry = candidate.provider_registry().unwrap();
            assert_eq!(
                registry
                    .resolve_asr(&"asr.openai".into())
                    .unwrap()
                    .selection
                    .connection
                    .api_key(),
                expected
            );
            assert!(applied.paths.contains(MIGRATED_OPENAI_STT_API_KEY_PATH));
            mask_env_overrides_for_save(&mut candidate, &applied.snapshots).unwrap();
            let registry = candidate.provider_registry().unwrap();
            assert!(
                registry
                    .resolve_asr(&"asr.openai".into())
                    .unwrap()
                    .selection
                    .connection
                    .api_key()
                    .is_none()
            );
        }
    }
}

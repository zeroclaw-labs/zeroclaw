//! Built-in availability, separate from execution authorization.

use serde::{Deserialize, Serialize};
use zeroclaw_macros::Configurable;

/// The approved minimal set. Optional selection cannot change permissions.
pub const CORE_TOOL_NAMES: &[&str] = &[
    "shell",
    "file_read",
    "file_write",
    "file_edit",
    "glob_search",
    "content_search",
    "memory_recall",
    "memory_store",
    "memory_forget",
    "web_fetch",
    "git_operations",
];

/// Native adapters for external services or separately installed applications.
pub const EXTERNAL_TOOL_NAMES: &[&str] = &[
    "browser",
    "capability_status",
    "browser_open",
    "browser_delegate",
    "screenshot",
    "text_browser",
    "pushover",
    "weather",
    "web_search_tool",
    "image_gen",
    "email_read",
    "email_search",
];

/// Model-visible built-in selection (`[tools]`), plus per-tool limits in its
/// subsections. Rebuild the registry after editing `optional`; the limits are
/// read live on each call.
#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct BuiltinToolsConfig {
    /// Built-in selection: `"*"`, the default, is full (every compiled-in
    /// built-in permitted by its config and policy); empty is minimal (eleven
    /// core tools). Named entries add tools to minimal and are redundant
    /// alongside `"*"`.
    pub optional: Vec<String>,

    /// Limits on files attached by the `send_via` tool (`[tools.send_via]`).
    #[nested]
    pub send_via: crate::schema::SendViaToolConfig,
}

impl Default for BuiltinToolsConfig {
    /// Full. Minimal is opt-in through an explicit `optional = []`.
    fn default() -> Self {
        Self {
            optional: vec!["*".to_string()],
            send_via: crate::schema::SendViaToolConfig::default(),
        }
    }
}

impl BuiltinToolsConfig {
    /// Availability only: callers must still enforce policy and prerequisites.
    pub fn is_enabled(&self, name: &str) -> bool {
        CORE_TOOL_NAMES.contains(&name)
            || self
                .optional
                .iter()
                .any(|entry| entry == name || entry == "*")
    }

    /// The entries that decide [`Self::is_enabled`], whatever their order.
    /// `"*"` makes every other entry redundant, and core tools need none.
    pub(crate) fn selection(&self) -> std::collections::BTreeSet<&str> {
        let all = self.optional.iter().any(|entry| entry == "*");
        self.optional
            .iter()
            .map(String::as_str)
            .filter(|entry| *entry == "*" || !(all || CORE_TOOL_NAMES.contains(entry)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_three_round_trip_preserves_optional_selection() {
        let config: crate::schema::Config = toml::from_str(
            "schema_version = 3\n[tools]\noptional = [\"calculator\", \"cron_list\"]\n",
        )
        .unwrap();
        assert_eq!(config.schema_version, 3);
        assert!(config.tools.is_enabled("calculator"));
        assert!(!config.tools.is_enabled("weather"));
        let saved = toml::to_string(&config).unwrap();
        let restored: crate::schema::Config = toml::from_str(&saved).unwrap();
        assert_eq!(restored.tools.optional, config.tools.optional);
    }

    #[test]
    fn optional_external_adapter_reports_compiled_out_in_lean_build() {
        let mut config = crate::schema::Config::default();
        config.tools.optional = vec!["weather".into()];
        let warnings = config.collect_warnings();
        let unavailable = warnings.iter().any(|warning| {
            warning.code == crate::validation_warnings::TOOL_COMPILED_OUT
                && warning.path == "tools.optional"
                && warning.message.contains("weather")
        });
        assert_eq!(unavailable, !cfg!(feature = "tools-external"));
    }

    #[test]
    fn absent_section_is_full_and_minimal_is_explicit() {
        let config = BuiltinToolsConfig::default();
        assert_eq!(config.optional, ["*"]);
        assert!(CORE_TOOL_NAMES.iter().all(|name| config.is_enabled(name)));
        assert!(config.is_enabled("cron_list"));
        let minimal = BuiltinToolsConfig {
            optional: Vec::new(),
            ..BuiltinToolsConfig::default()
        };
        assert!(CORE_TOOL_NAMES.iter().all(|name| minimal.is_enabled(name)));
        assert!(!minimal.is_enabled("cron_list"));
        assert!(!minimal.is_enabled("weather"));
    }
    #[test]
    fn existing_schema_three_config_defaults_to_full_without_migration() {
        for raw in [
            "schema_version = 3\nlocale = \"en\"\n",
            "schema_version = 3\nlocale = \"en\"\n[tools]\n",
        ] {
            let mut config: crate::schema::Config = toml::from_str(raw).unwrap();
            assert_eq!(config.schema_version, 3);
            assert_eq!(config.tools.optional, ["*"], "{raw}");
            assert!(config.tools.is_enabled("calculator"));
            assert!(!config.plugins.enabled);
            assert!(!config.plugins.auto_discover);
            config.set_prop("tools.optional", "[]").unwrap();
            assert!(!config.tools.is_enabled("calculator"));
            let saved = toml::to_string(&config).unwrap();
            let restored: crate::schema::Config = toml::from_str(&saved).unwrap();
            assert_eq!(restored.schema_version, 3);
            assert!(restored.tools.optional.is_empty());
            assert!(!restored.plugins.enabled);
            assert!(!restored.plugins.auto_discover);
        }
    }

    #[test]
    fn full_wildcard_reports_no_compiled_out_external_adapter() {
        let compiled_out = |config: &crate::schema::Config| -> Vec<String> {
            config
                .collect_warnings()
                .into_iter()
                .filter(|warning| {
                    warning.code == crate::validation_warnings::TOOL_COMPILED_OUT
                        && warning.path == "tools.optional"
                })
                .map(|warning| warning.message)
                .collect()
        };
        // Full, explicit or by default, selects only what this build carries.
        for optional in [None, Some(vec!["*"]), Some(vec!["*", "calculator"])] {
            let mut config = crate::schema::Config::default();
            if let Some(names) = &optional {
                config.tools.optional = names.iter().map(|name| (*name).to_string()).collect();
            }
            assert!(compiled_out(&config).is_empty(), "{optional:?}");
        }
        // A named adapter is still reported where the build lacks it.
        let mut named = crate::schema::Config::default();
        named.tools.optional = vec!["*".into(), "calculator".into(), "weather".into()];
        let warnings = compiled_out(&named);
        if cfg!(feature = "tools-external") {
            assert!(warnings.is_empty(), "{warnings:?}");
        } else {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].starts_with("weather was selected"));
            assert!(warnings[0].contains("tools-compat"));
            assert!(warnings[0].contains("cannot add compiled-out code"));
        }
    }
}

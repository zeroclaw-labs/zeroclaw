//! Integration catalog — schema-driven, single-loop.

pub const BUILTIN_TOOL_INTEGRATIONS: &[(&str, &str)] = &[
    ("Shell", "Terminal command execution"),
    ("File System", "Read/write files"),
    ("Weather", "Forecasts & conditions (wttr.in)"),
    (
        "Spawn SubAgent",
        "Spawn an ephemeral SubAgent that inherits this agent's identity",
    ),
];

use super::platform::PLATFORMS;
use super::{IntegrationCategory, IntegrationEntry, IntegrationStatus};
use zeroclaw_config::schema::Config;

fn bool_to_status(active: bool) -> IntegrationStatus {
    if active {
        IntegrationStatus::Active
    } else {
        IntegrationStatus::Available
    }
}

/// Map the schema-side `#[integration(category = "...")]` label to the
/// runtime enum. The schema crate intentionally keeps the label as a
/// string to avoid taking a dependency on this crate's enum.
fn parse_category(label: &str) -> IntegrationCategory {
    match label {
        "Chat" => IntegrationCategory::Chat,
        "AiModel" => IntegrationCategory::AiModel,
        "ToolsAutomation" => IntegrationCategory::ToolsAutomation,
        "Platform" => IntegrationCategory::Platform,
        // Defensive default; the schema's `#[integration(category = ...)]`
        // attribute is the source of truth for valid labels.
        _ => IntegrationCategory::ToolsAutomation,
    }
}

fn evaluate_model_provider_activation(
    config: &Config,
    info: &crate::ModelProviderInfo,
) -> IntegrationStatus {
    bool_to_status(
        config
            .providers
            .models
            .contains_model_provider_type(info.name),
    )
}

pub fn all_integrations(config: &Config) -> Vec<IntegrationEntry> {
    let channels = config
        .channels
        .channels()
        .into_iter()
        .map(|info| IntegrationEntry {
            name: info.name.to_string(),
            description: info.desc.to_string(),
            category: IntegrationCategory::Chat,
            status: if info.is_configuration_only() {
                IntegrationStatus::Unavailable
            } else {
                bool_to_status(info.configured)
            },
            key: Some(info.config_key.to_string()),
        });

    let toggles = config.integration_descriptors().into_iter().map(|d| {
        let category = parse_category(d.category);
        IntegrationEntry {
            name: d.display_name.to_string(),
            description: d.description.to_string(),
            category,
            status: bool_to_status(d.active),
            key: None,
        }
    });

    let providers = crate::list_model_providers().into_iter().map(|info| {
        let status = evaluate_model_provider_activation(config, &info);
        IntegrationEntry {
            name: info.display_name.to_string(),
            description: String::new(),
            category: IntegrationCategory::AiModel,
            status,
            key: Some(info.name.to_string()),
        }
    });

    let builtins = BUILTIN_TOOL_INTEGRATIONS
        .iter()
        .map(|(name, desc)| IntegrationEntry {
            name: (*name).to_string(),
            description: (*desc).to_string(),
            category: IntegrationCategory::ToolsAutomation,
            status: IntegrationStatus::Active,
            key: None,
        });

    let platforms = PLATFORMS.iter().map(|(name, available)| IntegrationEntry {
        name: (*name).to_string(),
        description: String::new(),
        category: IntegrationCategory::Platform,
        status: bool_to_status(*available),
        key: None,
    });

    channels
        .chain(toggles)
        .chain(providers)
        .chain(builtins)
        .chain(platforms)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_config::schema::Config;
    use zeroclaw_config::schema::{
        IMessageConfig, MatrixConfig, MatrixStreamMode, StreamMode, TelegramConfig,
    };
    use zeroclaw_config::traits::ChannelConfig;

    #[test]
    fn registry_has_entries() {
        let config = Config::default();
        let entries = all_integrations(&config);
        assert!(
            entries.len() >= 30,
            "Expected 30+ integrations, got {}",
            entries.len()
        );
    }

    #[test]
    fn all_categories_represented() {
        let config = Config::default();
        let entries = all_integrations(&config);
        for cat in IntegrationCategory::all() {
            let count = entries.iter().filter(|e| e.category == *cat).count();
            assert!(count > 0, "Category {cat:?} has no entries");
        }
    }

    #[test]
    fn no_duplicate_names() {
        let config = Config::default();
        let entries = all_integrations(&config);
        let mut seen = std::collections::HashSet::new();
        for entry in &entries {
            assert!(
                seen.insert(entry.name.clone()),
                "Duplicate integration name: {}",
                entry.name
            );
        }
    }

    #[test]
    fn channel_entries_carry_per_field_metadata_from_schema() {
        let config = Config::default();
        let entries = all_integrations(&config);
        let channel_count = entries
            .iter()
            .filter(|e| e.category == IntegrationCategory::Chat)
            .count();
        let channel_infos = config.channels.channels();
        assert_eq!(
            channel_count,
            channel_infos.len(),
            "every ChannelsConfig::channels() entry should produce exactly one Chat entry",
        );
        for info in &channel_infos {
            let entry = entries
                .iter()
                .find(|e| e.name == info.name)
                .unwrap_or_else(|| {
                    panic!(
                        "channel {:?} ({:?}) missing from registry",
                        info.name, info.desc,
                    )
                });
            assert!(
                !entry.name.is_empty(),
                "channel {:?} produced empty display name",
                info.name,
            );
            assert!(
                !entry.description.is_empty(),
                "channel {:?} missing description text",
                info.name,
            );
            assert_eq!(
                entry.key.as_deref(),
                Some(info.config_key),
                "channel {:?} entry must carry its schema config map key",
                info.name,
            );
        }
    }

    #[test]
    fn config_backed_entries_resolve_through_their_map_key_contract() {
        let config = Config::default();
        for entry in all_integrations(&config).iter().filter(|entry| {
            matches!(
                entry.category,
                IntegrationCategory::Chat | IntegrationCategory::AiModel
            )
        }) {
            let key = entry
                .key
                .as_deref()
                .unwrap_or_else(|| panic!("config-backed entry {:?} has no key", entry.name));
            let path = match entry.category {
                IntegrationCategory::Chat => format!("channels.{key}"),
                IntegrationCategory::AiModel => format!("providers.models.{key}"),
                _ => unreachable!(),
            };
            assert!(
                config.get_map_keys(&path).is_some(),
                "config-backed entry {:?} must resolve through map path `{path}`",
                entry.name,
            );
        }
    }

    #[test]
    fn ai_model_entries_carry_provider_family_key() {
        let config = Config::default();
        let entries = all_integrations(&config);
        for info in crate::list_model_providers() {
            let entry = entries
                .iter()
                .find(|e| e.category == IntegrationCategory::AiModel && e.name == info.display_name)
                .unwrap_or_else(|| {
                    panic!(
                        "AI-model entry for {:?} (display {:?}) must exist",
                        info.name, info.display_name,
                    )
                });
            assert_eq!(
                entry.key.as_deref(),
                Some(info.name),
                "AI-model entry {:?} must carry the provider family key, not a display-name slug",
                info.display_name,
            );
        }
    }

    #[test]
    fn zai_entry_key_survives_display_name_slug_mismatch() {
        // Regression: the Z.AI display name slugifies to
        // `z-ai`, but the config slot is `providers.models.zai`.
        let config = Config::default();
        let entries = all_integrations(&config);
        let zai = entries
            .iter()
            .find(|e| e.category == IntegrationCategory::AiModel && e.key.as_deref() == Some("zai"))
            .expect("Z.AI registry entry with family key `zai`");
        assert_eq!(zai.name, "Z.AI");
    }

    #[test]
    fn voice_call_is_unavailable_even_with_an_enabled_alias() {
        let mut config = Config::default();
        let status = |config: &Config| {
            all_integrations(config)
                .into_iter()
                .find(|entry| entry.key.as_deref() == Some("voice_call"))
                .unwrap()
                .status
        };
        assert_eq!(status(&config), IntegrationStatus::Unavailable);
        config.channels.voice_call.insert(
            "desk".into(),
            zeroclaw_config::scattered_types::VoiceCallConfig {
                enabled: true,
                account_id: "account".into(),
                auth_token: "token".into(),
                from_number: "+15550100".into(),
                ..Default::default()
            },
        );
        assert_eq!(status(&config), IntegrationStatus::Unavailable);
    }

    #[test]
    fn telegram_active_when_configured() {
        let mut config = Config::default();
        config.channels.telegram.insert(
            "default".to_string(),
            TelegramConfig {
                enabled: true,
                bot_token: "123:ABC".into(),
                api_base_url: zeroclaw_config::schema::TELEGRAM_OFFICIAL_API_BASE_URL.to_string(),
                stream_mode: StreamMode::default(),
                draft_update_interval_ms: 1000,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Off,
                multi_message_delay_ms: 800,
                interrupt_on_new_message: false,
                mention_only: false,
                trusted_groups: vec![],
                trusted_dm_users: vec![],
                unauthorized_message: None,
                per_user_session: true,
                passive_group_context: false,
                ack_reactions: None,
                proxy_url: None,
                approval_timeout_secs: 120,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
                debounce_ms: None,

                rich_messages: false,
                send_transcript: false,
                register_commands: true,
            },
        );
        let entries = all_integrations(&config);
        let display_name = <TelegramConfig as ChannelConfig>::name();
        let tg = entries.iter().find(|e| e.name == display_name).unwrap();
        assert!(matches!(tg.status, IntegrationStatus::Active));
    }

    #[test]
    fn telegram_available_when_not_configured() {
        let config = Config::default();
        let entries = all_integrations(&config);
        let display_name = <TelegramConfig as ChannelConfig>::name();
        let tg = entries.iter().find(|e| e.name == display_name).unwrap();
        assert!(matches!(tg.status, IntegrationStatus::Available));
    }

    #[test]
    fn imessage_active_when_configured() {
        let mut config = Config::default();
        config.channels.imessage.insert(
            "default".to_string(),
            IMessageConfig {
                enabled: true,
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
            },
        );
        let entries = all_integrations(&config);
        let display_name = <IMessageConfig as ChannelConfig>::name();
        let im = entries.iter().find(|e| e.name == display_name).unwrap();
        assert!(matches!(im.status, IntegrationStatus::Active));
    }

    #[test]
    fn imessage_available_when_not_configured() {
        let config = Config::default();
        let entries = all_integrations(&config);
        let display_name = <IMessageConfig as ChannelConfig>::name();
        let im = entries.iter().find(|e| e.name == display_name).unwrap();
        assert!(matches!(im.status, IntegrationStatus::Available));
    }

    #[test]
    fn matrix_active_when_configured() {
        let mut config = Config::default();
        config.channels.matrix.insert(
            "default".to_string(),
            MatrixConfig {
                ack_reaction_in_progress: None,
                ack_reaction_done: None,
                ack_reaction_error: None,
                enabled: true,
                homeserver: "https://m.org".into(),
                access_token: Some("tok".into()),
                user_id: None,
                device_id: None,
                owner_user_id: None,
                allowed_rooms: vec!["!r:m".into()],
                interrupt_on_new_message: false,
                stream_mode: MatrixStreamMode::default(),
                draft_update_interval_ms: 1500,
                multi_message_delay_ms: 800,
                stream_draft_lines: 10,
                message_max_bytes: 48_000,
                stream_draft_delete: true,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Status,
                stream_tool_arguments: Vec::new(),
                recovery_key: None,
                password: None,
                mention_only: false,
                approval_timeout_secs: 300,
                approval_typed_instructions: true,
                reply_in_thread: true,
                session_scope: zeroclaw_config::schema::MatrixSessionScope::default(),
                ack_reactions: Some(true),
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
            },
        );
        let entries = all_integrations(&config);
        let display_name = <MatrixConfig as ChannelConfig>::name();
        let mx = entries.iter().find(|e| e.name == display_name).unwrap();
        assert!(matches!(mx.status, IntegrationStatus::Active));
    }

    /// Look up a toggle integration's status by its descriptor display
    /// name. Each call to `Config::integration_descriptors()` is the
    /// schema-side source of truth, so the helper resolves the entry
    /// dynamically rather than hardcoding the display string.
    fn toggle_status(config: &Config, field_filter: impl Fn(&str) -> bool) -> IntegrationStatus {
        let descriptor = config
            .integration_descriptors()
            .into_iter()
            .find(|d| field_filter(d.display_name))
            .unwrap_or_else(|| panic!("expected toggle integration descriptor not present"));
        let entries = all_integrations(config);
        let entry = entries
            .iter()
            .find(|e| e.name == descriptor.display_name)
            .unwrap_or_else(|| {
                panic!(
                    "registry missing toggle integration entry for {:?}",
                    descriptor.display_name,
                )
            });
        entry.status
    }

    /// Build a config with an explicit `[browser]` flag pair so the four
    /// combinations below never depend on which flag happens to default
    /// to `true`.
    fn browser_config(enabled: bool, automation_enabled: bool) -> Config {
        let mut config = Config::default();
        config.browser.enabled = enabled;
        config.browser.automation_enabled = automation_enabled;
        config
    }

    #[test]
    fn browser_active_in_default_config() {
        // BrowserConfig::default() has enabled=true, so `browser_open` is
        // registered and the toggle is Active in the unconfigured registry
        // even though full automation is off.
        let config = Config::default();
        assert!(config.browser.enabled && !config.browser.automation_enabled);
        assert!(matches!(
            toggle_status(&config, |n| n == "Browser"),
            IntegrationStatus::Active
        ));
    }

    #[test]
    fn browser_available_when_disabled() {
        // Both flags off: the runtime registers neither `browser_open` nor
        // `browser`, so nothing about this section is live.
        let config = browser_config(false, false);
        assert!(matches!(
            toggle_status(&config, |n| n == "Browser"),
            IntegrationStatus::Available
        ));
    }

    #[test]
    fn browser_active_when_only_automation_enabled() {
        // `browser_open` is off but the full automation tool is registered.
        // Reporting Available here would hide a live Chrome/Chromium
        // surface from the operator.
        let config = browser_config(false, true);
        assert!(matches!(
            toggle_status(&config, |n| n == "Browser"),
            IntegrationStatus::Active
        ));
    }

    #[test]
    fn browser_active_when_both_flags_enabled() {
        let config = browser_config(true, true);
        assert!(matches!(
            toggle_status(&config, |n| n == "Browser"),
            IntegrationStatus::Active
        ));
    }

    /// The descriptor's status must track the same predicate the schema
    /// exposes, across every flag combination — the registry reads
    /// `integration_descriptor()`, so a drift between the two would show
    /// operators a status the runtime does not honour.
    #[test]
    fn browser_status_matches_schema_predicate_for_all_flag_combinations() {
        for (enabled, automation_enabled) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let config = browser_config(enabled, automation_enabled);
            let expected = if config.browser.integration_active() {
                IntegrationStatus::Active
            } else {
                IntegrationStatus::Available
            };
            let actual = toggle_status(&config, |n| n == "Browser");
            assert_eq!(
                actual, expected,
                "browser status mismatch for enabled={enabled}, \
                 automation_enabled={automation_enabled}"
            );
        }
    }

    #[test]
    fn google_workspace_available_in_default_config() {
        // GoogleWorkspaceConfig defaults to enabled=false.
        let config = Config::default();
        assert!(matches!(
            toggle_status(&config, |n| n == "Google Workspace"),
            IntegrationStatus::Available
        ));
    }

    #[test]
    fn google_workspace_active_when_enabled() {
        let mut config = Config::default();
        config.google_workspace.enabled = true;
        assert!(matches!(
            toggle_status(&config, |n| n == "Google Workspace"),
            IntegrationStatus::Active
        ));
    }

    #[test]
    fn cron_available_when_no_jobs_configured() {
        let config = Config::default();
        assert!(matches!(
            toggle_status(&config, |n| n == "Cron"),
            IntegrationStatus::Available
        ));
    }

    #[test]
    fn cron_active_when_any_job_configured() {
        // Cron is HashMap<String, CronJobDecl>; the descriptor's
        // `active` reflects `!cron.is_empty()`, so a single entry
        // (default-constructed) flips the toggle to Active.
        let mut config = Config::default();
        config.cron.insert(
            "daily-digest".to_string(),
            zeroclaw_config::schema::CronJobDecl::default(),
        );
        assert!(matches!(
            toggle_status(&config, |n| n == "Cron"),
            IntegrationStatus::Active
        ));
    }

    #[test]
    fn builtin_tool_integrations_always_active() {
        // Drift detector: every row in BUILTIN_TOOL_INTEGRATIONS must
        // surface as an Active entry. Adding / removing a built-in is
        // the single edit point.
        let config = Config::default();
        let entries = all_integrations(&config);
        for (name, _desc) in BUILTIN_TOOL_INTEGRATIONS {
            let entry = entries
                .iter()
                .find(|e| e.name == *name)
                .unwrap_or_else(|| panic!("built-in {name:?} missing from registry"));
            assert!(
                matches!(entry.status, IntegrationStatus::Active),
                "{name} should always be Active",
            );
        }
    }

    #[test]
    fn platforms_match_compile_time_constants() {
        let config = Config::default();
        let entries = all_integrations(&config);
        for (name, available) in PLATFORMS {
            let entry = entries
                .iter()
                .find(|e| e.name == *name)
                .unwrap_or_else(|| panic!("platform {name:?} missing from registry"));
            let expected = bool_to_status(*available);
            assert_eq!(
                entry.status, expected,
                "platform {name:?} status disagrees with PLATFORMS const",
            );
        }
    }

    #[test]
    fn populated_typed_slot_activates_corresponding_ai_integration() {
        for info in crate::list_model_providers() {
            let mut config = Config::default();
            assert!(
                config
                    .providers
                    .models
                    .ensure(info.name, "default")
                    .is_some(),
                "ModelProviderInfo {:?} must correspond to a typed slot \
                 (drift: name not in `for_each_model_provider_slot!`)",
                info.name,
            );
            let entries = all_integrations(&config);
            let integration = entries
                .iter()
                .find(|e| e.name == info.display_name)
                .unwrap_or_else(|| {
                    panic!(
                        "integration entry for {:?} (display {:?}) must exist",
                        info.name, info.display_name,
                    )
                });
            assert!(
                matches!(integration.status, IntegrationStatus::Active),
                "configuring slot {:?} must activate {:?} integration",
                info.name,
                info.display_name,
            );
        }
    }
}

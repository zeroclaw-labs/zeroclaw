#[cfg(all(feature = "agent-runtime", feature = "channel-acp-server"))]
mod acp_cli;
#[cfg(all(feature = "agent-runtime", feature = "channel-acp-server"))]
mod acp_retry_stop_notice_stdio;
#[cfg(feature = "channel-acp-server")]
mod acp_session_cwd_stdio;
#[cfg(feature = "agent-runtime")]
mod agent_memory_auto_recall;
mod agents_export_cli;
#[cfg(feature = "agent-runtime")]
mod auth_usage_cli;
#[cfg(feature = "agent-runtime")]
mod channel_identity_history;
#[cfg(all(feature = "agent-runtime", not(feature = "gateway")))]
mod cli_only_build;
#[cfg(all(feature = "agent-runtime", unix))]
mod config_auth_publication_cli;
#[cfg(all(feature = "agent-runtime", windows))]
mod config_auth_publication_cli_windows;
#[cfg(feature = "agent-runtime")]
mod config_dir_locale_regression;
mod config_migrate_env_notice;
mod config_patch_cli;
mod config_persistence;
mod config_schema;
#[cfg(feature = "agent-runtime")]
mod cost_status_cli;
#[cfg(feature = "agent-runtime")]
mod cron_delivery_cli;
mod cron_help_examples;
#[cfg(all(feature = "agent-runtime", feature = "gateway", target_os = "linux"))]
mod daemon_reload_address;
mod daemon_startup_feedback;
mod degraded_config_remediation;
#[cfg(all(feature = "agent-runtime", feature = "gateway", target_os = "linux"))]
mod desktop_cli_linux;
mod direct_cli_terminal_completion;
mod dockerignore_test;
#[cfg(feature = "agent-runtime")]
mod estop_cli;
#[cfg(feature = "gateway")]
mod gateway;
#[cfg(all(feature = "agent-runtime", feature = "gateway"))]
mod gateway_get_paircode_cli;
mod gemini_capabilities;
mod hardware_probe_feature_graph;
#[cfg(feature = "agent-runtime")]
mod interactive_memory_recall_limit;
#[cfg(feature = "agent-runtime")]
mod memory_reindex_cli;
#[cfg(feature = "agent-runtime")]
mod migrate_session_ownership_cli;
mod oidc_enrollment_cli;
mod otel_dependency_feature_regression;
mod plugin_feature_graph;
mod provider_resolution;
mod provider_schema;
#[cfg(all(feature = "agent-runtime", unix))]
mod quickstart_editor_cli;
#[cfg(feature = "agent-runtime")]
mod relay_claim_cli;
mod reply_target_field_regression;
mod schema_export_feature_graph;
mod security;
#[cfg(unix)]
mod sigpipe_cli;
mod skills_bundle_cli;
#[cfg(feature = "agent-runtime")]
mod sop_list_cli;
#[cfg(feature = "agent-runtime")]
mod status_memory_cli;
#[cfg(all(feature = "agent-runtime", feature = "channel-telegram", unix))]
mod telegram_live_update;
#[cfg(feature = "agent-runtime")]
mod verifiable_intent_notice_visibility;
#[cfg(feature = "gateway")]
mod whatsapp_webhook_security;

#[cfg(feature = "plugins-wasm")]
mod plugin_info_cli;
#[cfg(feature = "plugins-wasm")]
mod plugin_update_cli;

#[cfg(all(windows, feature = "plugins-wasm"))]
mod plugin_registry_windows_cli;

use crate::util_helpers::MaybeSet;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{
    Config, ProxyConfig, ProxyScope, runtime_proxy_config, set_runtime_proxy_config,
};

pub struct ProxyConfigTool {
    config: Arc<Config>,
    security: Arc<SecurityPolicy>,
}

impl ProxyConfigTool {
    pub fn new(config: Arc<Config>, security: Arc<SecurityPolicy>) -> Self {
        Self { config, security }
    }

    fn load_config_without_env(&self) -> anyhow::Result<Config> {
        let contents = self.read_config_text()?;
        self.parse_config_text(&contents)
    }

    fn read_config_text(&self) -> anyhow::Result<String> {
        fs::read_to_string(&self.config.config_path).map_err(|error| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": self.config.config_path.display().to_string(),
                        "error": format!("{}", error),
                    })),
                "proxy_config: failed to read config file"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {}: {error}",
                self.config.config_path.display()
            ))
        })
    }

    /// The strict load of `contents`, the text of `config.toml`.
    fn parse_config_text(&self, contents: &str) -> anyhow::Result<Config> {
        // Strict, not salvaging: `set` and `disable` act on what they read,
        // and a load that skipped a broken section holds that section's
        // defaults in its place.
        let mut parsed =
            zeroclaw_config::migration::migrate_to_current(contents).map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "path": self.config.config_path.display().to_string(),
                            "error": format!("{error:#}"),
                        })),
                    "proxy_config: failed to parse config file"
                );
                anyhow::Error::msg(format!(
                    "Failed to parse config file {}: {error:#}",
                    self.config.config_path.display()
                ))
            })?;
        parsed.config_path = self.config.config_path.clone();
        parsed.data_dir = self.config.data_dir.clone();
        // This value was parsed from the file at `config_path`; it holds
        // save-over provenance for the guard in `Config::save`.
        parsed.loaded_from = Some(parsed.config_path.clone());
        Ok(parsed)
    }

    /// Mark the `[proxy]` paths to save to take the file from `before` to
    /// `cfg.proxy`, and nothing else, so `save_dirty` leaves every other byte
    /// of the file as it is. A full save would rewrite the file from the
    /// typed config and drop each key the schema does not know.
    ///
    /// `contents` is the file `before` was loaded from. When the change
    /// leaves only defaults and the file's `[proxy]` holds nothing but the
    /// keys being reset, the table itself is removed, as a full save removes
    /// it; otherwise its header and any other key in it stay.
    fn mark_proxy_changes(
        cfg: &mut Config,
        before: &ProxyConfig,
        contents: &str,
    ) -> anyhow::Result<()> {
        let before = toml::Value::try_from(before)?;
        let after = toml::Value::try_from(&cfg.proxy)?;
        let default = toml::Value::try_from(ProxyConfig::default())?;
        let (Some(before), Some(after)) = (before.as_table(), after.as_table()) else {
            anyhow::bail!("proxy settings do not serialize as a TOML table");
        };
        let changed: std::collections::BTreeSet<&String> = before
            .keys()
            .chain(after.keys())
            .filter(|key| before.get(*key) != after.get(*key))
            .collect();
        let all_defaults = default.as_table() == Some(after);
        let on_disk = toml::from_str::<toml::Table>(contents)
            .ok()
            .and_then(|mut file| file.remove("proxy"));
        let only_reset_keys_on_disk = on_disk
            .as_ref()
            .and_then(toml::Value::as_table)
            .is_some_and(|proxy| proxy.keys().all(|key| changed.contains(key)));
        if !changed.is_empty() && all_defaults && only_reset_keys_on_disk {
            cfg.mark_dirty("proxy");
            return Ok(());
        }
        for key in changed {
            cfg.mark_dirty(&format!("proxy.{key}"));
        }
        Ok(())
    }

    fn require_write_access(&self) -> Option<ToolResult> {
        if !self.security.can_act() {
            return Some(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Action blocked: autonomy is read-only".into()),
            });
        }

        if !self.security.record_action() {
            return Some(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Action blocked: rate limit exceeded".into()),
            });
        }

        None
    }

    fn parse_scope(raw: &str) -> Option<ProxyScope> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "environment" | "env" => Some(ProxyScope::Environment),
            "zeroclaw" | "internal" | "core" => Some(ProxyScope::Zeroclaw),
            "services" | "service" => Some(ProxyScope::Services),
            _ => None,
        }
    }

    fn parse_string_list(raw: &Value, field: &str) -> anyhow::Result<Vec<String>> {
        if let Some(raw_string) = raw.as_str() {
            return Ok(raw_string
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(ToOwned::to_owned)
                .collect());
        }

        if let Some(array) = raw.as_array() {
            let mut out = Vec::new();
            for item in array {
                let value = item.as_str().ok_or_else(|| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"field": field})),
                        "proxy_config: array element must be a string"
                    );
                    anyhow::Error::msg(format!("'{field}' array must only contain strings"))
                })?;
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
            return Ok(out);
        }

        anyhow::bail!("'{field}' must be a string or string[]")
    }

    fn parse_optional_string_update(args: &Value, field: &str) -> anyhow::Result<MaybeSet<String>> {
        let Some(raw) = args.get(field) else {
            return Ok(MaybeSet::Unset);
        };

        if raw.is_null() {
            return Ok(MaybeSet::Null);
        }

        let value = raw
            .as_str()
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"field": field})),
                    "proxy_config: field must be a string or null"
                );
                anyhow::Error::msg(format!("'{field}' must be a string or null"))
            })?
            .trim()
            .to_string();

        let output = if value.is_empty() {
            MaybeSet::Null
        } else {
            MaybeSet::Set(value)
        };
        Ok(output)
    }

    fn proxy_url_for_display(raw: &str) -> String {
        // Environment values are not necessarily validated configuration URLs.
        let Ok(mut url) = reqwest::Url::parse(raw) else {
            return "[REDACTED]".into();
        };
        if !matches!(
            url.scheme(),
            "http" | "https" | "socks" | "socks5" | "socks5h"
        ) || url.host_str().is_none()
        {
            return "[REDACTED]".into();
        }
        if url.username().is_empty() && url.password().is_none() {
            return raw.to_owned();
        }
        if url.set_password(None).is_err() || url.set_username("REDACTED").is_err() {
            return "[REDACTED]".into();
        }
        url.into()
    }

    fn env_snapshot() -> Value {
        json!({
            "HTTP_PROXY": std::env::var("HTTP_PROXY").ok().as_deref().map(Self::proxy_url_for_display),
            "HTTPS_PROXY": std::env::var("HTTPS_PROXY").ok().as_deref().map(Self::proxy_url_for_display),
            "ALL_PROXY": std::env::var("ALL_PROXY").ok().as_deref().map(Self::proxy_url_for_display),
            "NO_PROXY": std::env::var("NO_PROXY").ok(),
        })
    }

    fn proxy_json(proxy: &ProxyConfig) -> Value {
        json!({
            "enabled": proxy.enabled,
            "scope": proxy.scope,
            "http_proxy": proxy.http_proxy.as_deref().map(Self::proxy_url_for_display),
            "https_proxy": proxy.https_proxy.as_deref().map(Self::proxy_url_for_display),
            "all_proxy": proxy.all_proxy.as_deref().map(Self::proxy_url_for_display),
            "no_proxy": proxy.normalized_no_proxy(),
            "services": proxy.normalized_services(),
        })
    }

    fn dns_pinned_tool_warnings(
        config: &Config,
    ) -> Vec<zeroclaw_config::validation_warnings::ValidationWarning> {
        config
            .collect_warnings()
            .into_iter()
            .filter(|warning| warning.code == "proxy_conflicts_with_dns_pinned_tools")
            .collect()
    }

    fn handle_get(&self) -> anyhow::Result<ToolResult> {
        let file_proxy = self.load_config_without_env()?.proxy;
        let runtime_proxy = runtime_proxy_config();
        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "proxy": Self::proxy_json(&file_proxy),
                "runtime_proxy": Self::proxy_json(&runtime_proxy),
                "environment": Self::env_snapshot(),
            }))?
            .into(),
            error: None,
        })
    }

    fn handle_list_services(&self) -> anyhow::Result<ToolResult> {
        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "supported_service_keys": ProxyConfig::supported_service_keys(),
                "supported_selectors": ProxyConfig::supported_service_selectors(),
                "dns_pinned_tool_constraints": {
                    "tool.http_request": "Cannot be proxied: selecting this key makes http_request fail closed so its validated DNS answer remains pinned.",
                    "tool.web_fetch": "Cannot be proxied and has no exact service key; selecting tool.* makes the standard web_fetch request fail closed.",
                    "tool.mcp": "MCP OAuth cannot be proxied: selecting this key makes the OAuth metadata, registration, and token requests fail closed so their pinned DNS answers remain authoritative."
                },
                "usage_example": {
                    "action": "set",
                    "scope": "services",
                    "services": ["model_provider.openai", "tool.browser", "channel.telegram"]
                }
            }))?
            .into(),
            error: None,
        })
    }

    async fn handle_set(&self, args: &Value) -> anyhow::Result<ToolResult> {
        let contents = self.read_config_text()?;
        let mut cfg = self.parse_config_text(&contents)?;
        let previous_scope = cfg.proxy.scope;
        let mut proxy = cfg.proxy.clone();
        let mut touched_proxy_url = false;

        if let Some(enabled) = args.get("enabled") {
            proxy.enabled = enabled.as_bool().ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "enabled"})),
                    "proxy_config: enabled must be boolean"
                );
                anyhow::Error::msg("'enabled' must be a boolean")
            })?;
        }

        if let Some(scope_raw) = args.get("scope") {
            let scope = scope_raw.as_str().ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "scope"})),
                    "proxy_config: scope must be string"
                );
                anyhow::Error::msg("'scope' must be a string")
            })?;
            proxy.scope = Self::parse_scope(scope).ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"scope": scope})),
                    "proxy_config: invalid scope"
                );
                anyhow::Error::msg(format!(
                    "Invalid scope '{scope}'. Use environment|zeroclaw|services"
                ))
            })?;
        }

        match Self::parse_optional_string_update(args, "http_proxy")? {
            MaybeSet::Set(update) => {
                proxy.http_proxy = Some(update);
                touched_proxy_url = true;
            }
            MaybeSet::Null => {
                proxy.http_proxy = None;
                touched_proxy_url = true;
            }
            MaybeSet::Unset => {}
        }

        match Self::parse_optional_string_update(args, "https_proxy")? {
            MaybeSet::Set(update) => {
                proxy.https_proxy = Some(update);
                touched_proxy_url = true;
            }
            MaybeSet::Null => {
                proxy.https_proxy = None;
                touched_proxy_url = true;
            }
            MaybeSet::Unset => {}
        }

        match Self::parse_optional_string_update(args, "all_proxy")? {
            MaybeSet::Set(update) => {
                proxy.all_proxy = Some(update);
                touched_proxy_url = true;
            }
            MaybeSet::Null => {
                proxy.all_proxy = None;
                touched_proxy_url = true;
            }
            MaybeSet::Unset => {}
        }

        if let Some(no_proxy_raw) = args.get("no_proxy") {
            proxy.no_proxy = Self::parse_string_list(no_proxy_raw, "no_proxy")?;
            touched_proxy_url = true;
        }

        if let Some(services_raw) = args.get("services") {
            proxy.services = Self::parse_string_list(services_raw, "services")?;
        }

        if args.get("enabled").is_none() && touched_proxy_url {
            // Keep auto-enable behavior when users provide a proxy URL, but
            // auto-disable when all proxy URLs are cleared in the same update.
            proxy.enabled = proxy.has_any_proxy_url();
        }

        proxy.no_proxy = proxy.normalized_no_proxy();
        proxy.services = proxy.normalized_services();
        proxy.validate()?;

        let before = std::mem::replace(&mut cfg.proxy, proxy.clone());
        let warnings = Self::dns_pinned_tool_warnings(&cfg);
        Self::mark_proxy_changes(&mut cfg, &before, &contents)?;
        cfg.save_dirty().await?;
        set_runtime_proxy_config(proxy.clone());

        let env_restart_required = (proxy.enabled && proxy.scope == ProxyScope::Environment)
            || previous_scope == ProxyScope::Environment;
        let message = if env_restart_required {
            "Proxy configuration updated (process environment variables cannot be mutated safely on a live multi-threaded runtime; update HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY in your service manager or shell environment before restarting the daemon, or switch to scope 'zeroclaw' / 'services' for live routing)"
        } else {
            "Proxy configuration updated"
        };

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": message,
                "proxy": Self::proxy_json(&proxy),
                "environment": Self::env_snapshot(),
                "warnings": warnings,
                "restart_required_for_env": env_restart_required,
            }))?
            .into(),
            error: None,
        })
    }

    async fn handle_disable(&self, args: &Value) -> anyhow::Result<ToolResult> {
        let contents = self.read_config_text()?;
        let mut cfg = self.parse_config_text(&contents)?;
        let clear_env_default = cfg.proxy.scope == ProxyScope::Environment;
        let before = cfg.proxy.clone();
        cfg.proxy.enabled = false;
        Self::mark_proxy_changes(&mut cfg, &before, &contents)?;
        cfg.save_dirty().await?;

        set_runtime_proxy_config(cfg.proxy.clone());

        let clear_env_requested = args
            .get("clear_env")
            .and_then(Value::as_bool)
            .unwrap_or(clear_env_default);
        let message = if clear_env_requested {
            "Proxy disabled (process environment variables cannot be mutated safely on a live multi-threaded runtime; unset HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY in your service manager or shell environment before restarting the daemon)"
        } else {
            "Proxy disabled"
        };

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": message,
                "proxy": Self::proxy_json(&cfg.proxy),
                "environment": Self::env_snapshot(),
                "restart_required_for_env": clear_env_requested,
            }))?
            .into(),
            error: None,
        })
    }

    fn handle_apply_env(&self) -> anyhow::Result<ToolResult> {
        anyhow::bail!(
            "Mutating process environment variables at runtime is unsafe in a multi-threaded daemon (Rust 2024 UB). Use scope 'zeroclaw' or 'services' for live proxy routing, or export HTTP_PROXY/HTTPS_PROXY/ALL_PROXY/NO_PROXY before starting ZeroClaw."
        )
    }

    fn handle_clear_env(&self) -> anyhow::Result<ToolResult> {
        anyhow::bail!(
            "Clearing process environment variables at runtime is unsafe in a multi-threaded daemon (Rust 2024 UB). Disable the proxy in config and restart the daemon."
        )
    }
}

#[async_trait]
impl Tool for ProxyConfigTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Saving config changes every agent's later runs, which RPC gates
        // behind `config:update`; the caller's principal does not reach them.
        true
    }

    fn name(&self) -> &str {
        "proxy_config"
    }

    fn description(&self) -> &str {
        "Manage ZeroClaw proxy settings (scope: environment | zeroclaw | services), including runtime and process env application"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["get", "set", "disable", "list_services", "apply_env", "clear_env"],
                    "default": "get"
                },
                "enabled": {
                    "type": "boolean",
                    "description": "Enable or disable proxy"
                },
                "scope": {
                    "type": "string",
                    "description": "Proxy scope: environment | zeroclaw | services"
                },
                "http_proxy": {
                    "type": ["string", "null"],
                    "description": "HTTP proxy URL"
                },
                "https_proxy": {
                    "type": ["string", "null"],
                    "description": "HTTPS proxy URL"
                },
                "all_proxy": {
                    "type": ["string", "null"],
                    "description": "Fallback proxy URL for all protocols"
                },
                "no_proxy": {
                    "description": "Comma-separated string or array of NO_PROXY entries",
                    "oneOf": [
                        {"type": "string"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "services": {
                    "description": "Comma-separated string or array of service selectors used when scope=services",
                    "oneOf": [
                        {"type": "string"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "clear_env": {
                    "type": "boolean",
                    "description": "When action=disable, clear process proxy environment variables"
                }
            }
        })
    }

    async fn execute(&self, args: Value) -> anyhow::Result<ToolResult> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("get")
            .to_ascii_lowercase();

        let result = match action.as_str() {
            "get" => self.handle_get(),
            "list_services" => self.handle_list_services(),
            "set" | "disable" | "apply_env" | "clear_env" => {
                if let Some(blocked) = self.require_write_access() {
                    return Ok(blocked);
                }

                match action.as_str() {
                    "set" => Box::pin(self.handle_set(&args)).await,
                    "disable" => Box::pin(self.handle_disable(&args)).await,
                    "apply_env" => self.handle_apply_env(),
                    "clear_env" => self.handle_clear_env(),
                    _ => Err(anyhow::Error::msg(format!(
                        "Unknown proxy action after validation: {action}"
                    ))),
                }
            }
            _ => anyhow::bail!(
                "Unknown action '{action}'. Valid: get, set, disable, list_services, apply_env, clear_env"
            ),
        };

        match result {
            Ok(outcome) => Ok(outcome),
            Err(error) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error.to_string()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    async fn test_config(tmp: &TempDir) -> Arc<Config> {
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config.save().await.unwrap();
        Arc::new(config)
    }

    #[tokio::test]
    async fn proxy_config_requires_an_unrestricted_principal() {
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(test_config(&tmp).await, test_security());
        assert!(tool.requires_unrestricted_principal());
    }

    /// A pre-V3 file: the daemon migrates it in memory and leaves the file on
    /// disk as it is, so the tool must read it through the same chain.
    #[tokio::test]
    async fn get_reads_a_schema_2_file_the_daemon_runs_from() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = r#"
schema_version = 2

[channels.discord]
enabled = true
bot_token = "tok"
guild_id = "123"

[proxy]
enabled = true
scope = "services"
http_proxy = "http://proxy.example:8080"
services = ["tool.browser"]
"#;
        std::fs::write(&config_path, raw).unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path,
            ..Config::default()
        };
        let tool = ProxyConfigTool::new(Arc::new(config), test_security());

        let result = tool.execute(json!({"action": "get"})).await.unwrap();
        assert!(result.success, "{:?}", result.error);
        let output: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["proxy"]["http_proxy"], "http://proxy.example:8080");
        assert_eq!(output["proxy"]["scope"], "services");
    }

    /// `set` saves the whole config it read. A load that skipped a broken
    /// section would write that section's defaults over the operator's file,
    /// so the tool refuses the file instead and leaves it as it was.
    #[tokio::test]
    async fn set_refuses_a_file_with_a_broken_section_and_leaves_it_untouched() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = format!(
            "schema_version = {}\n\n[gateway]\nport = \"8O80\"\nhost = \"10.0.0.5\"\n",
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        );
        std::fs::write(&config_path, &raw).unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: config_path.clone(),
            ..Config::default()
        };
        let tool = ProxyConfigTool::new(Arc::new(config), test_security());

        let result = tool
            .execute(json!({"action": "set", "scope": "zeroclaw", "http_proxy": "http://proxy.example:8080"}))
            .await
            .unwrap();
        assert!(!result.success, "{result:?}");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Failed to parse config file")),
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), raw);
        let siblings: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            siblings,
            ["config.toml"],
            "a refused action writes no sibling"
        );
    }

    fn tool_over_file(tmp: &TempDir, contents: &str) -> (std::path::PathBuf, ProxyConfigTool) {
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, contents).unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: config_path.clone(),
            ..Config::default()
        };
        (
            config_path,
            ProxyConfigTool::new(Arc::new(config), test_security()),
        )
    }

    fn proxy_on_disk(config_path: &std::path::Path) -> ProxyConfig {
        let contents = std::fs::read_to_string(config_path).unwrap();
        zeroclaw_config::migration::migrate_to_current(&contents)
            .unwrap()
            .proxy
    }

    /// `disable` writes the proxy field it changes and nothing else. A table
    /// the schema does not know survives on every schema version, including
    /// schema 1 and 2 files, which the save first migrates; a full save of
    /// the typed config deleted it.
    #[tokio::test]
    async fn disable_keeps_a_table_the_schema_does_not_know() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        const UNKNOWN_AND_PROXY: &str =
            "[review_extension]\nmarker = \"keep\"\n\n[proxy]\nenabled = true\n";
        for prefix in [
            "schema_version = 1\n\n[channels_config.discord]\nenabled = true\n\
             bot_token = \"fixture\"\nguild_id = \"123\"\n\n",
            "schema_version = 2\n\n[channels.discord]\nenabled = true\n\
             bot_token = \"fixture\"\nguild_id = \"123\"\n\n",
            "schema_version = 3\n\n",
            "schema_version = 4\n\n",
        ] {
            let tmp = TempDir::new().unwrap();
            let (config_path, tool) = tool_over_file(&tmp, &format!("{prefix}{UNKNOWN_AND_PROXY}"));

            let result = tool.execute(json!({"action": "disable"})).await.unwrap();
            assert!(result.success, "{prefix}{result:?}");
            let after = std::fs::read_to_string(&config_path).unwrap();
            let table = toml::from_str::<toml::Table>(&after).unwrap();
            assert_eq!(
                table
                    .get("review_extension")
                    .and_then(|extension| extension.get("marker"))
                    .and_then(toml::Value::as_str),
                Some("keep"),
                "{prefix}the unknown table is gone:\n{after}"
            );
            assert!(!proxy_on_disk(&config_path).enabled, "{after}");
        }
    }

    /// On a current file everything but the proxy fields the action changed
    /// keeps its bytes, comments and keys the schema does not know included.
    /// (Every save, full or incremental, puts a blank line before a section
    /// header that lacks one; this file already has them.)
    #[tokio::test]
    async fn set_and_disable_leave_the_rest_of_a_current_file_byte_identical() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let version = zeroclaw_config::migration::CURRENT_SCHEMA_VERSION;
        let rest = format!(
            "schema_version = {version}\n\n[review_extension]\n# operator note\n\
                    marker = 'keep' # trailing\n\n[tools]\noptional = [\"*\"]\n"
        );
        let (config_path, tool) = tool_over_file(
            &tmp,
            &format!(
                "{rest}\n[proxy]\nenabled = true\nhttp_proxy = \"http://old.example:8080\"\n\
                 review_key = \"keep\"\n"
            ),
        );

        let result = tool
            .execute(json!({"action": "set", "http_proxy": "http://new.example:3128"}))
            .await
            .unwrap();
        assert!(result.success, "{result:?}");
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            format!(
                "{rest}\n[proxy]\nenabled = true\nhttp_proxy = \"http://new.example:3128\"\n\
                 review_key = \"keep\"\n"
            )
        );

        let result = tool.execute(json!({"action": "disable"})).await.unwrap();
        assert!(result.success, "{result:?}");
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            format!(
                "{rest}\n[proxy]\nhttp_proxy = \"http://new.example:3128\"\nreview_key = \"keep\"\n"
            )
        );
    }

    /// For a current-schema file with no unknown key, in the form a full
    /// save writes it, what `set` and `disable` write is byte for byte what
    /// the full save they replaced wrote, including the removal of a
    /// `[proxy]` table left holding only defaults.
    #[tokio::test]
    async fn set_and_disable_write_what_a_full_save_wrote_on_a_current_file() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let files = [
            "schema_version = 4\n",
            "schema_version = 4\n\n[proxy]\nenabled = true\n",
            "schema_version = 4\n\n# operator note\n[gateway]\nport = 9000\n\n\
             [proxy]\nenabled = true\nhttp_proxy = \"http://proxy.example:8080\"\n",
            "schema_version = 4\n\n[proxy]\nenabled = true\nscope = \"services\"\n\
             https_proxy = \"http://proxy.example:8443\"\nservices = [\"tool.browser\"]\n\
             no_proxy = [\"localhost\"]\n\n[providers.models.openai.trial]\nmodel = \"m\"\n",
            "schema_version = 4\n\n[proxy]\nall_proxy = \"socks5h://proxy.example:1080\"\n\n\
             [runtime.docker]\ncpu_limit = 2.5\n",
            "schema_version = 4\n\n[web_search]\nprovider = \"brave\"\n\n\
             [proxy]\nenabled = true\nscope = \"environment\"\n",
        ];
        let actions = [
            json!({"action": "disable"}),
            json!({"action": "set", "http_proxy": "http://new.example:3128"}),
            json!({"action": "set", "http_proxy": null, "https_proxy": null, "all_proxy": null}),
            json!({"action": "set", "no_proxy": "internal.example"}),
            json!({"action": "set", "enabled": false}),
        ];
        let (mut identical, mut unordered) = (0, 0);
        for file in files {
            let staging = TempDir::new().unwrap();
            let (staged, _) = tool_over_file(&staging, file);
            let mut normalized = zeroclaw_config::migration::migrate_to_current(file).unwrap();
            normalized.config_path = staged.clone();
            normalized.loaded_from = Some(staged.clone());
            normalized.save().await.unwrap();
            let file = std::fs::read_to_string(&staged).unwrap();

            for action in &actions {
                let tmp = TempDir::new().unwrap();
                let (config_path, tool) = tool_over_file(&tmp, &file);
                let result = tool.execute(action.clone()).await.unwrap();
                if !result.success {
                    // `set` validates the proxy it would write; a refusal
                    // writes nothing.
                    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), file);
                    continue;
                }
                let written = std::fs::read_to_string(&config_path).unwrap();
                let proxy = proxy_on_disk(&config_path);
                if action["action"] == "disable" {
                    assert!(!proxy.enabled);
                }
                if action.get("http_proxy").is_some_and(Value::is_string) {
                    assert_eq!(proxy.http_proxy.as_deref(), Some("http://new.example:3128"));
                }

                // What the full save wrote: the strict load of the same file
                // with the same resulting proxy, saved whole.
                let full = TempDir::new().unwrap();
                let (full_path, _) = tool_over_file(&full, &file);
                let mut cfg = zeroclaw_config::migration::migrate_to_current(&file).unwrap();
                cfg.config_path = full_path.clone();
                cfg.loaded_from = Some(full_path.clone());
                cfg.proxy = proxy;
                cfg.save().await.unwrap();
                let saved_whole = std::fs::read_to_string(&full_path).unwrap();

                // The incremental saver adds keys new to a table in an
                // unspecified order, the full save in key order. Where an
                // action adds two or more, only the content is compared.
                let proxy_keys = |text: &str| -> Vec<String> {
                    toml::from_str::<toml::Table>(text)
                        .unwrap()
                        .get("proxy")
                        .and_then(toml::Value::as_table)
                        .map(|proxy| proxy.keys().cloned().collect())
                        .unwrap_or_default()
                };
                let before_keys = proxy_keys(&file);
                let added = proxy_keys(&written)
                    .into_iter()
                    .filter(|key| !before_keys.contains(key))
                    .count();
                if added >= 2 {
                    assert_eq!(
                        toml::from_str::<toml::Table>(&written).unwrap(),
                        toml::from_str::<toml::Table>(&saved_whole).unwrap(),
                        "{action} on\n{file}"
                    );
                    unordered += 1;
                } else {
                    assert_eq!(
                        written, saved_whole,
                        "{action} on\n{file}\nincremental:\n{written}\nfull save:\n{saved_whole}"
                    );
                    identical += 1;
                }
            }
        }
        assert_eq!(
            (identical, unordered),
            (27, 3),
            "(byte-identical, compared by content)"
        );
    }

    #[test]
    fn proxy_display_redacts_userinfo_and_invalid_values() {
        for (raw, expected) in [
            (
                "http://fixture-user:fixture-pass@proxy.example:8080",
                "http://REDACTED@proxy.example:8080/",
            ),
            (
                "https://fixture-user@proxy.example",
                "https://REDACTED@proxy.example/",
            ),
            (
                "socks5h://:fixture-pass@proxy.example:1080",
                "socks5h://REDACTED@proxy.example:1080",
            ),
            (
                "socks5://fixture%40user:fixture%3Apass@proxy.example:1080",
                "socks5://REDACTED@proxy.example:1080",
            ),
            ("http://proxy.example:8080", "http://proxy.example:8080"),
            ("socks://[::1]:1080", "socks://[::1]:1080"),
            ("http://fixture-user:fixture-pass@[invalid", "[REDACTED]"),
            ("fixture-user:fixture-pass@proxy.example:8080", "[REDACTED]"),
            (
                "custom:fixture-user:fixture-pass@proxy.example",
                "[REDACTED]",
            ),
        ] {
            assert_eq!(ProxyConfigTool::proxy_url_for_display(raw), expected);
        }
        let empty = ProxyConfigTool::proxy_json(&ProxyConfig::default());
        for key in ["http_proxy", "https_proxy", "all_proxy"] {
            assert!(empty[key].is_null());
        }
    }

    #[tokio::test]
    async fn proxy_snapshots_redact_credentials_without_changing_configuration() {
        const CHILD: &str = "ZEROCLAW_TEST_PROXY_REDACTION_CHILD";
        const HTTP: &str = "http://fixture-user:fixture-pass@proxy.example:8080";
        const HTTPS: &str = "https://fixture-user@proxy.example:8443";
        const ALL: &str = "socks5h://fixture%40user:fixture%3Apass@proxy.example:1080";
        const INVALID: &str = "http://fixture-user:fixture-pass@[invalid";

        // Run real environment reads in a child without mutating the test runner's environment.
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "proxy_config::tests::proxy_snapshots_redact_credentials_without_changing_configuration",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HTTP_PROXY", HTTP)
                .env("HTTPS_PROXY", INVALID)
                .env("ALL_PROXY", ALL)
                .env("NO_PROXY", "localhost,.example")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());
        for args in [
            json!({"action": "set", "scope": "zeroclaw", "http_proxy": HTTP,
                "https_proxy": HTTPS, "all_proxy": ALL, "no_proxy": ["localhost"]}),
            json!({"action": "get"}),
            json!({"action": "disable", "clear_env": false}),
        ] {
            let is_get = args["action"] == "get";
            let result = tool.execute(args).await.unwrap();
            assert!(result.success, "{:?}", result.error);
            for secret in [
                "fixture-user",
                "fixture-pass",
                "fixture%40user",
                "fixture%3Apass",
            ] {
                assert!(!result.output.contains(secret));
            }
            let output: Value = serde_json::from_str(&result.output).unwrap();
            assert_eq!(
                output["proxy"]["http_proxy"],
                "http://REDACTED@proxy.example:8080/"
            );
            assert_eq!(
                output["proxy"]["https_proxy"],
                "https://REDACTED@proxy.example:8443/"
            );
            assert_eq!(
                output["proxy"]["all_proxy"],
                "socks5h://REDACTED@proxy.example:1080"
            );
            assert_eq!(output["proxy"]["no_proxy"], json!(["localhost"]));
            if is_get {
                assert_eq!(output["runtime_proxy"], output["proxy"]);
            }
            assert_eq!(
                output["environment"]["HTTP_PROXY"],
                "http://REDACTED@proxy.example:8080/"
            );
            assert_eq!(output["environment"]["HTTPS_PROXY"], "[REDACTED]");
            assert_eq!(
                output["environment"]["ALL_PROXY"],
                "socks5h://REDACTED@proxy.example:1080"
            );
            assert_eq!(output["environment"]["NO_PROXY"], "localhost,.example");

            for proxy in [
                tool.load_config_without_env().unwrap().proxy,
                runtime_proxy_config(),
            ] {
                assert_eq!(proxy.http_proxy.as_deref(), Some(HTTP));
                assert_eq!(proxy.https_proxy.as_deref(), Some(HTTPS));
                assert_eq!(proxy.all_proxy.as_deref(), Some(ALL));
            }
            assert_eq!(std::env::var("HTTP_PROXY").unwrap(), HTTP);
            assert_eq!(std::env::var("HTTPS_PROXY").unwrap(), INVALID);
            assert_eq!(std::env::var("ALL_PROXY").unwrap(), ALL);
        }
    }

    #[tokio::test]
    async fn list_services_action_returns_known_keys() {
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let result = tool
            .execute(json!({"action": "list_services"}))
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("model_provider.openai"));
        assert!(result.output.contains("tool.http_request"));
        let output: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(
            output["dns_pinned_tool_constraints"]["tool.http_request"],
            "Cannot be proxied: selecting this key makes http_request fail closed so its validated DNS answer remains pinned."
        );
        assert!(
            output["dns_pinned_tool_constraints"]["tool.web_fetch"]
                .as_str()
                .unwrap()
                .contains("tool.*")
        );
        assert_eq!(
            output["usage_example"]["services"],
            json!(["model_provider.openai", "tool.browser", "channel.telegram"])
        );
    }

    #[tokio::test]
    async fn set_scope_services_requires_services_entries() {
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let result = tool
            .execute(json!({
                "action": "set",
                "enabled": true,
                "scope": "services",
                "http_proxy": "http://127.0.0.1:7890",
                "services": []
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("proxy.scope='services'")
        );
    }

    #[tokio::test]
    async fn set_and_get_round_trip_proxy_scope() {
        // The production `set` path writes the process-global runtime proxy
        // state; hold the shared test guard so concurrent reader tests see a
        // consistent value and this test's writes are restored afterwards.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let set_result = tool
            .execute(json!({
                "action": "set",
                "scope": "services",
                "http_proxy": "http://127.0.0.1:7890",
                "services": ["model_provider.openai", "tool.http_request"]
            }))
            .await
            .unwrap();
        assert!(set_result.success, "{:?}", set_result.error);
        let set_output: Value = serde_json::from_str(&set_result.output).unwrap();
        assert_eq!(
            set_output["warnings"][0]["code"],
            "proxy_conflicts_with_dns_pinned_tools"
        );
        assert_eq!(set_output["warnings"][0]["path"], "proxy.services");
        assert!(
            set_output["warnings"][0]["message"]
                .as_str()
                .unwrap()
                .contains("http_request")
        );

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        assert!(get_result.success);
        assert!(get_result.output.contains("model_provider.openai"));
        assert!(get_result.output.contains("services"));
    }

    #[tokio::test]
    async fn set_null_proxy_url_clears_existing_value() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let set_result = tool
            .execute(json!({
                "action": "set",
                "http_proxy": "http://127.0.0.1:7890"
            }))
            .await
            .unwrap();
        assert!(set_result.success, "{:?}", set_result.error);

        let clear_result = tool
            .execute(json!({
                "action": "set",
                "http_proxy": null
            }))
            .await
            .unwrap();
        assert!(clear_result.success, "{:?}", clear_result.error);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        assert!(get_result.success);
        let parsed: Value = serde_json::from_str(&get_result.output).unwrap();
        assert!(parsed["proxy"]["http_proxy"].is_null());
        assert!(parsed["runtime_proxy"]["http_proxy"].is_null());
    }

    #[tokio::test]
    async fn apply_env_and_clear_env_refuse_live_process_env_mutation() {
        let tmp = TempDir::new().unwrap();
        let tool = ProxyConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let apply = tool.execute(json!({"action": "apply_env"})).await.unwrap();
        assert!(!apply.success);
        assert!(
            apply
                .error
                .unwrap_or_default()
                .contains("multi-threaded daemon")
        );

        let clear = tool.execute(json!({"action": "clear_env"})).await.unwrap();
        assert!(!clear.success);
        assert!(
            clear
                .error
                .unwrap_or_default()
                .contains("multi-threaded daemon")
        );
    }
}

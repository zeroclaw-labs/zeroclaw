use crate::model_call::{
    DirectToolModelCall, ToolModelCallDisposition, ToolModelCallGate, ToolModelCallOutcome,
};
use crate::util_helpers::MaybeSet;
use anyhow::Context;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use zeroclaw_api::tool::{GoalChildOperationError, Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{
    ClassificationRule, Config, DelegateTargetConfig, ModelProviderConfig, ModelRouteConfig,
};
use zeroclaw_providers::ProviderDispatch;

const DEFAULT_AGENT_MAX_DEPTH: u32 = zeroclaw_config::runtime_defaults::MAX_DELEGATION_DEPTH;
const DEFAULT_AGENT_MAX_ITERATIONS: usize = zeroclaw_config::runtime_defaults::MAX_TOOL_ITERATIONS;
const SCENARIO_REQUIRED_STRING_FIELDS: [&str; 3] = ["hint", "model_provider", "model"];

/// Why a model probe failed.
///
/// A local provider-construction failure is not a transient request failure:
/// nothing was ever sent, and the saved configuration cannot produce a usable
/// provider on reload. The linked issue requires that such a failure cannot pass
/// model validation, so the two are kept distinct all the way to the operator-visible
/// `ToolResult` instead of being flattened into one `anyhow::Error` and sorted
/// by the chat-oriented `is_non_retryable` heuristic.
///
/// Both variants carry the effective model the probe had resolved when the
/// failure happened, so operator-facing diagnostics can name the model that
/// was actually validated rather than the one saved on disk.
#[derive(Debug)]
enum ProbeFailure {
    /// The provider could not be built from the effective configuration.
    /// `model` is `None` when the failure happened before the effective
    /// model was resolved, i.e. the environment layer could not be rebuilt.
    Construction {
        model: Option<String>,
        error: anyhow::Error,
    },
    /// The provider was built and the ping request for `model` failed.
    Request {
        model: String,
        error: anyhow::Error,
    },
    Refused {
        model: String,
        error: anyhow::Error,
    },
    Stopped {
        model: String,
        call: ToolModelCallDisposition,
        stop: anyhow::Error,
    },
}

#[derive(Debug)]
enum ProbeConfigFailure {
    Decryption,
    EnvironmentOverride(anyhow::Error),
    Task(anyhow::Error),
}

impl ProbeFailure {
    fn error(&self) -> &anyhow::Error {
        match self {
            Self::Construction { error, .. }
            | Self::Request { error, .. }
            | Self::Refused { error, .. } => error,
            Self::Stopped { stop, .. } => stop,
        }
    }

    /// The effective model the probe resolved before failing, if it got that far.
    fn model(&self) -> Option<&str> {
        match self {
            Self::Construction { model, .. } => model.as_deref(),
            Self::Request { model, .. }
            | Self::Refused { model, .. }
            | Self::Stopped { model, .. } => Some(model),
        }
    }

    /// True when the new configuration must not be kept.
    ///
    /// Construction failures are always fatal. Request failures defer to the
    /// existing retry classifier, so transient network conditions still keep
    /// the new config.
    fn is_fatal(&self) -> bool {
        match self {
            Self::Construction { .. } => true,
            Self::Request { error, .. } => zeroclaw_providers::reliable::is_non_retryable(error),
            Self::Refused { .. } => false,
            Self::Stopped { call, .. } => matches!(
                call,
                ToolModelCallDisposition::Failed {
                    non_retryable: true
                }
            ),
        }
    }
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error())
    }
}

/// Test-only stand-in for the provider probe, keyed by config path so
/// concurrently running tests do not take each other's gate. An armed gate
/// holds the probe of the next `set_default` on that config until the test
/// releases it, so a test can act inside the probe window without a network
/// endpoint. Inert unless armed.
#[cfg(test)]
mod test_probe_gate {
    use super::ProbeFailure;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    /// How the held probe ends. Dropping the sender lets it pass.
    pub(super) enum Release {
        Reject,
        Panic,
    }

    struct Armed {
        reached: oneshot::Sender<()>,
        release: oneshot::Receiver<Release>,
    }

    static GATES: Mutex<Option<HashMap<PathBuf, Armed>>> = Mutex::new(None);

    pub(super) struct Gate {
        /// Fires when the probe reaches the gate.
        pub(super) reached: oneshot::Receiver<()>,
        pub(super) release: oneshot::Sender<Release>,
    }

    pub(super) fn arm(config_path: &Path) -> Gate {
        let (reached_tx, reached) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        GATES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(
                config_path.to_path_buf(),
                Armed {
                    reached: reached_tx,
                    release: release_rx,
                },
            );
        Gate { reached, release }
    }

    /// The outcome of a held probe, or `None` when no gate is armed.
    pub(super) async fn hold(config_path: &Path) -> Option<Result<(), ProbeFailure>> {
        let armed = GATES
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|gates| gates.remove(config_path))?;
        let _ = armed.reached.send(());
        match armed.release.await {
            Err(_) => Some(Ok(())),
            Ok(Release::Reject) => Some(Err(ProbeFailure::Construction {
                model: None,
                error: anyhow::Error::msg("rejected by the test probe gate"),
            })),
            Ok(Release::Panic) => panic!("test probe gate: probe panicked"),
        }
    }
}

/// What one `set_default` call wrote to its alias, for the rollback after a
/// failed probe.
struct SetDefaultWrite {
    /// The alias before this call; `None` when this call created it.
    previous: Option<ModelProviderConfig>,
    /// The alias's typed values as this call saved them.
    written: ModelProviderConfig,
    /// A created alias's table as this call left it in the file.
    written_table: Option<toml::Value>,
    model_was_set: bool,
    temperature_was_set: bool,
}

/// What a `set_default` rollback did, for the message the call returns.
#[derive(Debug, Default)]
struct RolledBack {
    /// Another writer removed the alias during the probe.
    alias_gone: bool,
    /// The alias this call created was removed.
    removed_alias: bool,
    /// The alias this call created was kept: another writer wrote to it.
    kept_new_alias: bool,
    /// The model was restored, to this value.
    model: Option<Option<String>>,
    /// The temperature was restored, to this value.
    temperature: Option<Option<f64>>,
    /// Values this call set that another writer changed; those were kept.
    kept: Vec<&'static str>,
}

impl RolledBack {
    /// Name what the rollback restored, removed or kept, and nothing else.
    fn describe(&self, provider_name: &str) -> String {
        let mut parts = Vec::new();
        if self.alias_gone {
            parts.push(format!(
                "Another writer removed '{provider_name}' during the probe, so nothing was \
                 rolled back."
            ));
        }
        if self.removed_alias {
            parts.push(format!(
                "Removed the newly created '{provider_name}' alias."
            ));
        }
        if self.kept_new_alias {
            parts.push(format!(
                "Kept the newly created '{provider_name}' alias, which another writer changed \
                 during the probe."
            ));
        }
        match &self.model {
            Some(Some(model)) => parts.push(format!("Reverted to '{model}'.")),
            Some(None) => parts.push("Cleared the model this call set.".to_string()),
            None => {}
        }
        match self.temperature {
            Some(Some(temperature)) => {
                parts.push(format!("Restored temperature {temperature}."));
            }
            Some(None) => parts.push("Cleared the temperature this call set.".to_string()),
            None => {}
        }
        if !self.kept.is_empty() {
            parts.push(format!(
                "Kept the {} another writer changed during the probe.",
                self.kept.join(" and ")
            ));
        }
        if parts.is_empty() {
            parts.push("This call changed nothing, so nothing was rolled back.".to_string());
        }
        parts.join(" ")
    }
}

/// Aliases a `set_default` call in this process has written and is still
/// verifying, by config file: from its first write to the end of its probe
/// and any rollback.
static ALIASES_BEING_VERIFIED: std::sync::Mutex<
    std::collections::BTreeSet<(std::path::PathBuf, String)>,
> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// One `set_default` call's claim on its alias. An overlapping call on the
/// same alias would take this call's unvalidated value for the previous one
/// and could restore it after both probes fail, so it is refused instead.
/// Dropping the claim releases it, whether the call returns, panics or is
/// cancelled.
struct AliasBeingVerified {
    key: (std::path::PathBuf, String),
}

impl AliasBeingVerified {
    fn claim(config_path: &std::path::Path, provider_name: &str) -> anyhow::Result<Self> {
        let key = (config_path.to_path_buf(), provider_name.to_string());
        let claimed = ALIASES_BEING_VERIFIED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
        if !claimed {
            anyhow::bail!(
                "A change to '{provider_name}' is still being verified; try again once it \
                 finishes."
            );
        }
        Ok(Self { key })
    }
}

impl Drop for AliasBeingVerified {
    fn drop(&mut self) {
        ALIASES_BEING_VERIFIED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

pub struct ModelRoutingConfigTool {
    config: Arc<Config>,
    security: Arc<SecurityPolicy>,
    model_call_gate: Arc<dyn ToolModelCallGate>,
}

/// Construct large configuration futures outside the caller's poll frame.
/// Boxing an already constructed future still reserves stack there in debug builds.
#[inline(never)]
fn boxed_config_write<F: std::future::Future>(make: impl FnOnce() -> F) -> std::pin::Pin<Box<F>> {
    Box::pin(make())
}

impl ModelRoutingConfigTool {
    pub fn new(config: Arc<Config>, security: Arc<SecurityPolicy>) -> Self {
        Self {
            config,
            security,
            model_call_gate: Arc::new(DirectToolModelCall),
        }
    }

    /// Use the host's admission and accounting gate for availability probes.
    pub fn with_model_call_gate(mut self, gate: Arc<dyn ToolModelCallGate>) -> Self {
        self.model_call_gate = gate;
        self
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
                "model_routing_config: failed to read config file"
            );
            anyhow::Error::msg(format!(
                "Failed to read config file {}: {error}",
                self.config.config_path.display()
            ))
        })
    }

    /// The strict load of `contents`, the text of `config.toml`.
    fn parse_config_text(&self, contents: &str) -> anyhow::Result<Config> {
        let mut parsed =
            zeroclaw_config::migration::migrate_to_current(contents).map_err(|error| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "path": self.config.config_path.display().to_string(),
                            "error": format!("{}", error),
                        })),
                    "model_routing_config: failed to parse config file"
                );
                anyhow::Error::msg(format!(
                    "Failed to parse config file {}: {error}",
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

    fn risk_profile_is_shared(cfg: &Config, profile: &str, owner: &str) -> bool {
        cfg.agents.iter().any(|(agent_name, agent)| {
            agent_name != owner && agent.risk_profile.as_str().trim() == profile
        })
    }

    fn runtime_profile_is_shared(cfg: &Config, profile: &str, owner: &str) -> bool {
        cfg.agents.iter().any(|(agent_name, agent)| {
            agent_name != owner && agent.runtime_profile.as_str().trim() == profile
        })
    }

    fn mark_serialized_profile_leaves<T: serde::Serialize + ?Sized>(
        cfg: &mut Config,
        prefix: &str,
        profile: &T,
    ) -> anyhow::Result<()> {
        fn visit(cfg: &mut Config, path: &str, value: &toml::Value) {
            if let toml::Value::Table(table) = value
                && !table.is_empty()
            {
                for (key, value) in table {
                    visit(cfg, &format!("{path}.{key}"), value);
                }
            } else {
                cfg.mark_dirty(path);
            }
        }

        let serialized = toml::Value::try_from(profile)
            .context("failed to serialize isolated agent profile for persistence")?;
        visit(cfg, prefix, &serialized);
        Ok(())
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
                        "model_routing_config: array element must be a string"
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

    fn parse_delegate_targets(
        raw: &Value,
        field: &str,
    ) -> anyhow::Result<Vec<DelegateTargetConfig>> {
        // Keep the config-editing tool as permissive as the schema loader:
        // operators may pass a comma-separated legacy string, a string array,
        // or object entries with explicit mode. The stored config still uses
        // `DelegateTargetConfig`, so mode semantics are not reimplemented here.
        if let Some(raw_string) = raw.as_str() {
            return Ok(raw_string
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(DelegateTargetConfig::bounded)
                .collect());
        }

        if let Some(array) = raw.as_array() {
            let mut out = Vec::new();
            for item in array {
                let mut target: DelegateTargetConfig =
                    serde_json::from_value(item.clone()).map_err(|error| {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Reject
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "field": field,
                                "error": format!("{}", error),
                            })),
                            "model_routing_config: delegate target element has invalid shape"
                        );
                        anyhow::Error::msg(format!(
                            "'{field}' array must contain strings or objects with agent/mode: {error}"
                        ))
                    })?;
                target.agent = target.agent.trim().to_string();
                if !target.agent.is_empty() {
                    out.push(target);
                }
            }
            return Ok(out);
        }

        anyhow::bail!("'{field}' must be a string, string[], or delegate target object[]")
    }

    fn validate_scenario_required_strings(args: &Value) -> anyhow::Result<()> {
        let invalid: Vec<&str> = SCENARIO_REQUIRED_STRING_FIELDS
            .iter()
            .copied()
            .filter(|field| {
                args.get(*field)
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.trim().is_empty())
            })
            .collect();
        if !invalid.is_empty() {
            anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                "tool-model-routing-config-invalid-scenario",
                &[
                    ("required", &SCENARIO_REQUIRED_STRING_FIELDS.join(", ")),
                    ("invalid", &invalid.join(", ")),
                ],
            ));
        }
        Ok(())
    }

    fn parse_non_empty_string(args: &Value, field: &str) -> anyhow::Result<String> {
        let value = args
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": field})),
                    "model_routing_config: missing required string param"
                );
                anyhow::Error::msg(format!("Missing '{field}'"))
            })?
            .trim();

        if value.is_empty() {
            anyhow::bail!("'{field}' must not be empty");
        }

        Ok(value.to_string())
    }

    fn reject_unknown_model_provider_family(family: &str, name: &str) -> anyhow::Result<()> {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "model_provider_family": family,
                    "name": name,
                })),
            "model_routing_config: unknown model_provider family"
        );
        anyhow::bail!("unknown model_provider type `{family}`. no typed slot in ModelProviders")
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
                    "model_routing_config: field must be string or null"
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

    fn parse_optional_f64_update(args: &Value, field: &str) -> anyhow::Result<MaybeSet<f64>> {
        let Some(raw) = args.get(field) else {
            return Ok(MaybeSet::Unset);
        };

        if raw.is_null() {
            return Ok(MaybeSet::Null);
        }

        let value = raw.as_f64().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field})),
                "model_routing_config: field must be number or null"
            );
            anyhow::Error::msg(format!("'{field}' must be a number or null"))
        })?;
        Ok(MaybeSet::Set(value))
    }

    fn parse_optional_usize_update(args: &Value, field: &str) -> anyhow::Result<MaybeSet<usize>> {
        let Some(raw) = args.get(field) else {
            return Ok(MaybeSet::Unset);
        };

        if raw.is_null() {
            return Ok(MaybeSet::Null);
        }

        let raw_value = raw.as_u64().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field})),
                "model_routing_config: usize field must be non-negative integer or null"
            );
            anyhow::Error::msg(format!("'{field}' must be a non-negative integer or null"))
        })?;
        let value = usize::try_from(raw_value).map_err(|_| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field, "raw_value": raw_value})),
                "model_routing_config: usize value too large"
            );
            anyhow::Error::msg(format!("'{field}' is too large for this platform"))
        })?;
        Ok(MaybeSet::Set(value))
    }

    fn parse_optional_u32_update(args: &Value, field: &str) -> anyhow::Result<MaybeSet<u32>> {
        let Some(raw) = args.get(field) else {
            return Ok(MaybeSet::Unset);
        };

        if raw.is_null() {
            return Ok(MaybeSet::Null);
        }

        let raw_value = raw.as_u64().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field})),
                "model_routing_config: u32 field must be non-negative integer or null"
            );
            anyhow::Error::msg(format!("'{field}' must be a non-negative integer or null"))
        })?;
        let value = u32::try_from(raw_value).map_err(|_| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field, "raw_value": raw_value})),
                "model_routing_config: u32 value too large"
            );
            anyhow::Error::msg(format!("'{field}' must fit in u32"))
        })?;
        Ok(MaybeSet::Set(value))
    }

    fn parse_optional_i32_update(args: &Value, field: &str) -> anyhow::Result<MaybeSet<i32>> {
        let Some(raw) = args.get(field) else {
            return Ok(MaybeSet::Unset);
        };

        if raw.is_null() {
            return Ok(MaybeSet::Null);
        }

        let raw_value = raw.as_i64().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field})),
                "model_routing_config: i32 field must be integer or null"
            );
            anyhow::Error::msg(format!("'{field}' must be an integer or null"))
        })?;
        let value = i32::try_from(raw_value).map_err(|_| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field, "raw_value": raw_value})),
                "model_routing_config: i32 value out of range"
            );
            anyhow::Error::msg(format!("'{field}' must fit in i32"))
        })?;
        Ok(MaybeSet::Set(value))
    }

    fn parse_optional_bool(args: &Value, field: &str) -> anyhow::Result<Option<bool>> {
        let Some(raw) = args.get(field) else {
            return Ok(None);
        };

        let value = raw.as_bool().ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"field": field})),
                "model_routing_config: field must be boolean"
            );
            anyhow::Error::msg(format!("'{field}' must be a boolean"))
        })?;
        Ok(Some(value))
    }

    fn scenario_row(route: &ModelRouteConfig, rule: Option<&ClassificationRule>) -> Value {
        let classification = rule.map(|r| {
            json!({
                "keywords": r.keywords,
                "patterns": r.patterns,
                "min_length": r.min_length,
                "max_length": r.max_length,
                "priority": r.priority,
            })
        });

        json!({
            "hint": route.hint,
            "model_provider": route.model_provider,
            "model": route.model,
            "api_key_configured": route
                .api_key
                .as_ref()
                .is_some_and(|value| !value.trim().is_empty()),
            "classification": classification,
        })
    }

    fn snapshot(cfg: &Config) -> Value {
        let mut routes = cfg.model_routes.clone();
        routes.sort_by(|a, b| a.hint.cmp(&b.hint));

        let mut rules = cfg.query_classification.rules.clone();
        rules.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.hint.cmp(&b.hint))
        });

        let mut scenarios = Vec::with_capacity(routes.len());
        for route in &routes {
            let rule = rules.iter().find(|r| r.hint == route.hint);
            scenarios.push(Self::scenario_row(route, rule));
        }

        let classification_only_rules: Vec<Value> = rules
            .iter()
            .filter(|rule| !routes.iter().any(|route| route.hint == rule.hint))
            .map(|rule| {
                json!({
                    "hint": rule.hint,
                    "keywords": rule.keywords,
                    "patterns": rule.patterns,
                    "min_length": rule.min_length,
                    "max_length": rule.max_length,
                    "priority": rule.priority,
                })
            })
            .collect();

        let mut agents: BTreeMap<String, Value> = BTreeMap::new();
        for (name, agent) in &cfg.agents {
            let risk = cfg.risk_profiles.get(agent.risk_profile.as_str());
            let runtime = cfg.runtime_profiles.get(agent.runtime_profile.as_str());
            agents.insert(
                name.clone(),
                json!({
                    "model_provider": agent.model_provider,
                    "risk_profile": agent.risk_profile,
                    "runtime_profile": agent.runtime_profile,
                    "max_delegation_depth": runtime.map(|r| r.max_delegation_depth),
                    "agentic": runtime.map(|r| r.agentic),
                    "allowed_tools": risk.map(|r| &r.allowed_tools),
                    "deny_all_tools": risk.map(|r| r.deny_all_tools),
                    "max_tool_iterations": runtime.map(|r| r.max_tool_iterations),
                    "delegate_same_risk_profile": agent.delegate_same_risk_profile,
                    "delegates": agent.delegates,
                }),
            );
        }

        json!({
            "query_classification": {
                "enabled": cfg.query_classification.enabled,
                "rules_count": cfg.query_classification.rules.len(),
            },
            "scenarios": scenarios,
            "classification_only_rules": classification_only_rules,
            "agents": agents,
        })
    }

    fn normalize_and_sort_routes(routes: &mut Vec<ModelRouteConfig>) {
        routes.retain(|route| !route.hint.trim().is_empty());
        routes.sort_by(|a, b| a.hint.cmp(&b.hint));
    }

    fn normalize_and_sort_rules(rules: &mut Vec<ClassificationRule>) {
        rules.retain(|rule| !rule.hint.trim().is_empty());
        rules.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.hint.cmp(&b.hint))
        });
    }

    fn has_rule_matcher(rule: &ClassificationRule) -> bool {
        !rule.keywords.is_empty()
            || !rule.patterns.is_empty()
            || rule.min_length.is_some()
            || rule.max_length.is_some()
    }

    fn ensure_rule_defaults(rule: &mut ClassificationRule, hint: &str) {
        if !Self::has_rule_matcher(rule) {
            rule.keywords = vec![hint.to_string()];
        }
    }

    fn handle_get(&self) -> anyhow::Result<ToolResult> {
        let cfg = self.load_config_without_env()?;
        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&Self::snapshot(&cfg))?.into(),
            error: None,
        })
    }

    fn handle_list_hints(&self) -> anyhow::Result<ToolResult> {
        let cfg = self.load_config_without_env()?;
        let mut route_hints: Vec<String> =
            cfg.model_routes.iter().map(|r| r.hint.clone()).collect();
        route_hints.sort();
        route_hints.dedup();

        let mut classification_hints: Vec<String> = cfg
            .query_classification
            .rules
            .iter()
            .map(|r| r.hint.clone())
            .collect();
        classification_hints.sort();
        classification_hints.dedup();

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "model_route_hints": route_hints,
                "classification_hints": classification_hints,
                "example": {
                    "conversation": {
                        "action": "upsert_scenario",
                        "hint": "conversation",
                        "model_provider": "kimi",
                        "model": "moonshot-v1-8k",
                        "classification_enabled": false
                    },
                    "coding": {
                        "action": "upsert_scenario",
                        "hint": "coding",
                        "model_provider": "openai",
                        "model": "gpt-5.3-codex",
                        "classification_enabled": true,
                        "keywords": ["code", "bug", "refactor", "test"],
                        "patterns": ["```"],
                        "priority": 50
                    }
                }
            }))?
            .into(),
            error: None,
        })
    }

    async fn handle_set_default(&self, args: &Value) -> anyhow::Result<ToolResult> {
        let provider_update = Self::parse_optional_string_update(args, "model_provider")?;
        let model_update = Self::parse_optional_string_update(args, "model")?;
        let temperature_update = Self::parse_optional_f64_update(args, "temperature")?;

        let any_update = !matches!(provider_update, MaybeSet::Unset)
            || !matches!(model_update, MaybeSet::Unset)
            || !matches!(temperature_update, MaybeSet::Unset);

        if !any_update {
            anyhow::bail!(
                "set_default requires at least one of: model_provider, model, temperature"
            );
        }

        let model_was_set = !matches!(model_update, MaybeSet::Unset);
        let temperature_was_set = !matches!(temperature_update, MaybeSet::Unset);

        // This load-modify-save serializes with the process's other config
        // writers, which commit under the same lock. It is released before
        // the probe: holding it across a network call would stall every
        // config write for as long as the provider takes to answer.
        let config_write_lock = zeroclaw_config::write_lock::shared_config_write_lock();
        let save_guard = config_write_lock.lock().await;
        let contents = self.read_config_text()?;
        let mut cfg = self.parse_config_text(&contents)?;

        // Determine which models entry to update.
        let (type_k, alias_k) = match &provider_update {
            MaybeSet::Set(model_provider) => model_provider
                .split_once('.')
                .map(|(t, a)| (t.to_string(), a.to_string()))
                .unwrap_or_else(|| (model_provider.clone(), "default".to_string())),
            MaybeSet::Null | MaybeSet::Unset => {
                // Update whichever entry already exists, or create a placeholder.
                cfg.providers
                    .models
                    .iter_entries()
                    .next()
                    .map(|(t, a, _)| (t.to_string(), a.to_string()))
                    .unwrap_or_else(|| ("custom".to_string(), "default".to_string()))
            }
        };

        let provider_name = format!("{type_k}.{alias_k}");
        // Held until this call's probe and any rollback end, on every exit
        // path, so an overlapping call cannot take this call's unvalidated
        // value for the one to restore.
        let _verifying = AliasBeingVerified::claim(&self.config.config_path, &provider_name)?;

        // Capture previous provider entry for rollback on probe failure.
        let previous_provider_entry = cfg.providers.models.find(&type_k, &alias_k).cloned();
        let new_alias_path = previous_provider_entry
            .is_none()
            .then(|| Self::new_alias_dirty_path(&cfg, &contents, &type_k, &alias_k))
            .transpose()?;
        let entry = cfg
            .providers
            .models
            .ensure(&type_k, &alias_k)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "model_provider_type": &type_k,
                            "alias": &alias_k,
                        })),
                    "model_routing_config: unknown model_provider type"
                );
                anyhow::Error::msg(format!(
                    "unknown model_provider type `{type_k}`. no typed slot in ModelProviders"
                ))
            })?;

        match model_update {
            MaybeSet::Set(model) => entry.model = Some(model),
            MaybeSet::Null => entry.model = None,
            MaybeSet::Unset => {}
        }

        match temperature_update {
            MaybeSet::Set(temperature) => {
                if !(0.0..=2.0).contains(&temperature) {
                    anyhow::bail!("'temperature' must be between 0.0 and 2.0");
                }
                entry.temperature = Some(temperature);
            }
            MaybeSet::Null => {
                entry.temperature = None;
            }
            MaybeSet::Unset => {}
        }
        let written_entry = entry.clone();

        // Write only what this call changes, so every other byte of the file
        // stays as it is; a full save would rewrite the file from the typed
        // config and drop each key the schema does not know.
        let alias_path = format!("providers.models.{type_k}.{alias_k}");
        match &new_alias_path {
            Some(path) => cfg.mark_dirty(path),
            None => {
                if model_was_set {
                    cfg.mark_dirty(&format!("{alias_path}.model"));
                }
                if temperature_was_set {
                    cfg.mark_dirty(&format!("{alias_path}.temperature"));
                }
            }
        }
        cfg.save_dirty().await?;
        // A new alias as this call left it in the file, every key included:
        // the rollback removes the alias only while it is still exactly this.
        let written_alias_table = if new_alias_path.is_some() {
            fs::read_to_string(&self.config.config_path)
                .ok()
                .and_then(|text| Self::alias_table_on_disk(&text, &type_k, &alias_k))
        } else {
            None
        };
        drop(save_guard);

        // Probe the effective model with a minimal API call to catch invalid
        // model IDs before the channel hot-reload picks up the change. The
        // saved model is read only to name something in diagnostics when the
        // probe failed before it resolved the effective one.
        let current_model = cfg
            .providers
            .models
            .find(&type_k, &alias_k)
            .and_then(|e| e.model.clone());
        if let Err(probe_err) = self.probe_model(&cfg, &provider_name).await {
            let probe_err = match probe_err {
                ProbeFailure::Refused { error, .. } => {
                    if error.is::<GoalChildOperationError>() {
                        return Err(error.context(format!("model_routing_config: availability probe for '{provider_name}' was not admitted; the saved change was kept")).context(GoalChildOperationError));
                    }
                    return Err(
                        error.context(crate::i18n::get_required_tool_string_with_args(
                            "tool-model-routing-config-error-probe-not-admitted",
                            &[("alias", &provider_name)],
                        )),
                    );
                }
                ProbeFailure::Stopped { call, stop, .. } => {
                    let diagnostic = if matches!(
                        call,
                        ToolModelCallDisposition::Failed {
                            non_retryable: true
                        }
                    ) {
                        let restored = previous_provider_entry.is_some();
                        match previous_provider_entry {
                            Some(previous) => {
                                if let Some(slot) = cfg.providers.models.ensure(&type_k, &alias_k) {
                                    *slot = previous;
                                }
                            }
                            None => {
                                cfg.providers.models.remove_alias(&type_k, &alias_k);
                            }
                        }
                        match cfg.save().await {
                            Err(error) => format!(
                                "model_routing_config: saving the rollback for '{provider_name}' failed after its availability probe stopped the Goal: {error:#}"
                            ),
                            Ok(()) if restored => format!(
                                "model_routing_config: availability probe for '{provider_name}' failed and stopped the Goal; the previous settings were restored"
                            ),
                            Ok(()) => format!(
                                "model_routing_config: availability probe for '{provider_name}' failed and stopped the Goal; the newly created alias was removed"
                            ),
                        }
                    } else {
                        format!(
                            "model_routing_config: availability probe for '{provider_name}' stopped the Goal; the saved change was kept"
                        )
                    };
                    return Err(stop.context(diagnostic).context(GoalChildOperationError));
                }
                other => other,
            };
            // Name the model the probe actually validated. Only a failure
            // that happened before the effective model was resolved falls
            // back to the saved model, since nothing else exists to name.
            let model_name = probe_err
                .model()
                .or(current_model.as_deref())
                .unwrap_or("environment-effective model");
            if probe_err.is_fatal() {
                // Restore the previous values when the alias existed. When it
                // did not, this `set_default` call is what created the alias,
                // so leaving it behind would persist an alias that just failed
                // validation. Remove it instead, unless another writer has
                // written to it since.
                let wrote = SetDefaultWrite {
                    previous: previous_provider_entry,
                    written: written_entry,
                    written_table: written_alias_table,
                    model_was_set,
                    temperature_was_set,
                };
                // Boxed: the rollback holds a whole `Config` across its save,
                // and an unoptimized build would otherwise carry that state
                // in this call's own frame.
                let rolled_back =
                    boxed_config_write(|| self.roll_back_set_default(&type_k, &alias_k, &wrote))
                        .await
                        .map_err(|error| {
                            anyhow::Error::msg(format!(
                                "Model '{model_name}' failed validation, and rolling back \
                                 '{provider_name}' failed, so it may still hold the rejected \
                                 value: {error}"
                            ))
                        })?;
                let reverted_to = rolled_back.describe(&provider_name);

                if zeroclaw_providers::dispatch::is_unaccounted_goal_tool_call(probe_err.error()) {
                    let message = crate::i18n::get_required_tool_string(
                        "tool-model-call-gate-goal-probe-unsupported",
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: format!("{message} {reverted_to}").into(),
                        error: Some(message),
                    });
                }
                let safe_probe_err = zeroclaw_providers::sanitize_api_error(&probe_err.to_string());

                return Ok(ToolResult {
                    success: false,
                    output: format!(
                        "Model '{model_name}' is not available: {safe_probe_err}. {reverted_to}"
                    )
                    .into(),
                    error: Some(safe_probe_err),
                });
            }
            // Retryable request errors (e.g. transient network issues) — keep
            // the new config and let the resilient wrapper handle retries.
            // Construction failures never reach here; they are fatal above.
            let safe_probe_err = zeroclaw_providers::sanitize_api_error(&probe_err.to_string());
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(
                        ::serde_json::json!({"model": model_name, "probe_err": safe_probe_err})
                    ),
                "Model probe returned retryable error (keeping new config)"
            );
        }

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": "Default model_provider/model settings updated",
                "config": Self::snapshot(&cfg),
            }))?
            .into(),
            error: None,
        })
    }

    /// The dirty path that adds new alias `<type_k>.<alias_k>` the way a full
    /// save writes it: the shallowest table on its path that neither the file
    /// nor the loaded config holds yet, written whole. Writing the alias alone
    /// would add an empty header for each missing parent table. A table the
    /// file already holds is never written whole, so nothing in it is lost.
    fn new_alias_dirty_path(
        cfg: &Config,
        contents: &str,
        type_k: &str,
        alias_k: &str,
    ) -> anyhow::Result<String> {
        let on_disk = toml::from_str::<toml::Table>(contents).unwrap_or_default();
        let in_file = |path: &[&str]| {
            let mut table = Some(&on_disk);
            for segment in path {
                table = table.and_then(|table| table.get(*segment)?.as_table());
            }
            table.is_some()
        };
        let providers_unset = toml::Value::try_from(&cfg.providers)?
            == toml::Value::try_from(zeroclaw_config::providers::Providers::default())?;
        let models_unset = cfg.providers.models.iter_entries().next().is_none();
        let family_unset = !cfg.providers.models.contains_model_provider_type(type_k);
        for (path, unset) in [
            (&["providers"][..], providers_unset),
            (&["providers", "models"][..], models_unset),
            (&["providers", "models", type_k][..], family_unset),
        ] {
            if unset && !in_file(path) {
                return Ok(path.join("."));
            }
        }
        Ok(format!("providers.models.{type_k}.{alias_k}"))
    }

    /// The `[providers.models.<type_k>.<alias_k>]` table in `contents` as it
    /// is, keys the schema does not know included.
    fn alias_table_on_disk(contents: &str, type_k: &str, alias_k: &str) -> Option<toml::Value> {
        let mut file = toml::from_str::<toml::Table>(contents).ok()?;
        let mut value = file.remove("providers")?;
        for segment in ["models", type_k, alias_k] {
            value = value.as_table_mut()?.remove(segment)?;
        }
        Some(value)
    }

    /// Undo what `set_default` saved to `<type_k>.<alias_k>`, and nothing else.
    ///
    /// Another writer may save while the probe is pending, so the file is
    /// read again under the config write lock, only the values this call
    /// wrote are restored, each only while it still holds what this call
    /// wrote, and only those paths are saved. Saving the pre-probe snapshot
    /// instead would revert every config change made during the probe.
    ///
    /// An alias this call created is removed only while its table in the
    /// file is exactly `written_table`, what this call left there. Any other
    /// key in it, including one the typed config does not hold, means another
    /// writer wrote to it: the alias stays and only this call's values are
    /// cleared. Without `written_table` the alias is never removed.
    async fn roll_back_set_default(
        &self,
        type_k: &str,
        alias_k: &str,
        wrote: &SetDefaultWrite,
    ) -> anyhow::Result<RolledBack> {
        let SetDefaultWrite {
            previous,
            written,
            written_table,
            model_was_set,
            temperature_was_set,
        } = wrote;
        let (previous, written_table) = (previous.as_ref(), written_table.as_ref());
        let config_write_lock = zeroclaw_config::write_lock::shared_config_write_lock();
        let _guard = config_write_lock.lock().await;
        let contents = self.read_config_text()?;
        let mut cfg = self.parse_config_text(&contents)?;
        let alias_path = format!("providers.models.{type_k}.{alias_k}");
        let mut rolled_back = RolledBack::default();
        let Some(current) = cfg.providers.models.find(type_k, alias_k).cloned() else {
            rolled_back.alias_gone = true;
            return Ok(rolled_back);
        };

        if previous.is_none() {
            let on_disk = Self::alias_table_on_disk(&contents, type_k, alias_k);
            if on_disk.is_some() && on_disk.as_ref() == written_table {
                cfg.providers.models.remove_alias(type_k, alias_k);
                cfg.mark_dirty(&alias_path);
                cfg.save_dirty().await?;
                rolled_back.removed_alias = true;
                return Ok(rolled_back);
            }
            rolled_back.kept_new_alias = true;
        }

        // An alias this call created that another writer has since written to
        // stays; only the values this call set on it are cleared.
        let Some(entry) = cfg.providers.models.ensure(type_k, alias_k) else {
            rolled_back.alias_gone = true;
            return Ok(rolled_back);
        };
        let mut dirty = Vec::new();
        if *model_was_set {
            if current.model == written.model {
                let restored = previous.and_then(|p| p.model.clone());
                entry.model.clone_from(&restored);
                dirty.push(format!("{alias_path}.model"));
                rolled_back.model = Some(restored);
            } else {
                rolled_back.kept.push("model");
            }
        }
        if *temperature_was_set {
            if current.temperature == written.temperature {
                let restored = previous.and_then(|p| p.temperature);
                entry.temperature = restored;
                dirty.push(format!("{alias_path}.temperature"));
                rolled_back.temperature = Some(restored);
            } else {
                rolled_back.kept.push("temperature");
            }
        }
        for path in &dirty {
            cfg.mark_dirty(path);
        }
        cfg.save_dirty().await?;
        Ok(rolled_back)
    }

    /// Build the configuration the probe validates against, using the same
    /// precedence a post-save reload applies.
    ///
    /// `cfg` was just loaded via `load_config_without_env`, which parses the
    /// on-disk TOML as-is and never decrypts `#[secret]` fields — so any
    /// persisted API key is still `enc2:`-ciphertext at this point, exactly
    /// as `save()` last wrote it. `load_or_init` decrypts and *then* applies
    /// the `ZEROCLAW_*` override layer, which is the final in-memory
    /// authority (see `docs/book/src/reference/env-vars.md`, persistence
    /// boundary). Reproducing only the decrypt half would validate the model
    /// against whatever is on disk while the reloaded runtime uses the
    /// environment values — the probe could then authenticate against the
    /// wrong account, or send an environment-provided credential to the
    /// stored URI rather than the effective one. Overrides also reach sibling
    /// fields the probe depends on (`uri`, OAuth material, headers, timeouts,
    /// and every runtime option resolved by
    /// `provider_runtime_options_for_alias`), so the layer is applied whole
    /// rather than field by field.
    ///
    /// This is a private working copy; the caller's `cfg` — and therefore
    /// what reaches disk — is untouched.
    async fn effective_config_for_probe(cfg: &Config) -> Result<Config, ProbeConfigFailure> {
        let effective = cfg.clone();
        tokio::task::spawn_blocking(move || Self::build_effective_config_for_probe(effective))
            .await
            .map_err(|error| ProbeConfigFailure::Task(anyhow::Error::new(error)))?
    }

    fn build_effective_config_for_probe(
        mut effective: Config,
    ) -> Result<Config, ProbeConfigFailure> {
        let zeroclaw_dir = effective
            .config_path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| effective.config_path.clone());
        let store =
            zeroclaw_config::security::SecretStore::new(&zeroclaw_dir, effective.secrets.encrypt);
        effective
            .decrypt_secrets(&store)
            .map_err(|_| ProbeConfigFailure::Decryption)?;
        let applied = zeroclaw_config::env_overrides::apply_env_overrides(&mut effective)
            .map_err(ProbeConfigFailure::EnvironmentOverride)?;
        effective.env_overridden_paths = applied.paths;
        effective.pre_override_snapshots = applied.snapshots;
        Ok(effective)
    }

    /// Send a minimal 1-token chat request to verify the model is accessible.
    /// The model is taken from the effective alias entry alone, so it is
    /// always the one a reload would serve.
    ///
    /// Returns `Ok(())` if the probe succeeds **or** if no API key or model
    /// resolves for the effective alias, or the saved config's secrets cannot
    /// be decrypted. Those skips let an operator configure an alias while
    /// offline without turning an unrelated auth/decryption condition into
    /// a model-validity failure.
    /// Environment-override reconstruction errors remain distinct and fatal:
    /// they mean the probe could not rebuild the runtime-effective config.
    /// A failure to construct the model_provider is likewise surfaced as an
    /// `Err` rather than treated as a passing probe.
    ///
    /// Errors are classified via [`ProbeFailure`] so the caller can tell a
    /// local construction failure from a request failure.
    async fn probe_model(&self, cfg: &Config, provider_name: &str) -> Result<(), ProbeFailure> {
        #[cfg(test)]
        if let Some(outcome) = test_probe_gate::hold(&cfg.config_path).await {
            return outcome;
        }

        // Resolve alias identity, endpoint, credentials, and runtime options
        // from the effective post-reload view of what was just saved — disk
        // decrypted, then the `ZEROCLAW_*` layer applied on top — rather than
        // from the pre-update runtime snapshot or from disk alone.
        let effective = match Self::effective_config_for_probe(cfg).await {
            Ok(effective) => effective,
            Err(ProbeConfigFailure::Decryption) => return Ok(()),
            Err(
                ProbeConfigFailure::EnvironmentOverride(error) | ProbeConfigFailure::Task(error),
            ) => {
                return Err(ProbeFailure::Construction { model: None, error });
            }
        };
        let (family, alias) = provider_name
            .split_once('.')
            .unwrap_or((provider_name, "default"));

        // The freshly reconstructed configuration is the sole credential
        // authority, including current environment overrides. A missing key
        // must stay missing: the startup snapshot may retain a credential the
        // operator has since removed from disk or the environment.
        if effective
            .providers
            .models
            .find(family, alias)
            .and_then(|entry| entry.api_key.as_deref())
            .is_none_or(|key| key.trim().is_empty())
        {
            return Ok(());
        }

        // Probe the model the post-reload runtime will actually serve, and
        // take it from the effective entry alone. A `ZEROCLAW_*` override on
        // the alias's `model` field is authoritative in memory after load, so
        // falling back to the saved value would validate a model the runtime
        // never uses — and could roll the disk change back over a model that
        // was never going to be served. The override layer also treats an
        // empty value as an explicit clear of an optional field, and a saved
        // fallback would silently undo that clear.
        //
        // No effective model means the reloaded runtime resolves none for this
        // alias (such an entry is only usable through routes that carry their
        // own model), so there is nothing to validate and the probe stops
        // before dispatch instead of failing the update.
        let probe_entry = effective.providers.models.find(family, alias);
        let Some(probe_model_name) = probe_entry
            .and_then(|e| e.model.clone())
            .filter(|value| !value.trim().is_empty())
        else {
            return Ok(());
        };
        // The temperature the served turns send for this alias: the configured
        // one, or none, so the provider's own default applies. A fixed value
        // here would fail the probe, and revert the change, for a model that
        // rejects any temperature but serves the alias's turns fine.
        let probe_temperature = probe_entry.and_then(|e| e.temperature);

        // Provider construction can refresh credentials, so refuse an
        // unaccounted Goal probe before building the provider as well.
        self.model_call_gate
            .check_provider_construction()
            .map_err(|error| ProbeFailure::Request {
                model: probe_model_name.clone(),
                error,
            })?;
        let effective_for_build = effective.clone();
        let provider_name_for_build = provider_name.to_string();
        let model_provider = tokio::task::spawn_blocking(move || {
            zeroclaw_providers::create_model_provider_from_ref(
                &effective_for_build,
                &provider_name_for_build,
            )
        })
        .await
        .map_err(|join_error| ProbeFailure::Construction {
            model: Some(probe_model_name.clone()),
            error: anyhow::Error::msg(format!(
                "model provider construction task failed: {join_error}"
            )),
        })?
        .map_err(|error| ProbeFailure::Construction {
            model: Some(probe_model_name.clone()),
            error,
        })?;

        let dispatcher = ProviderDispatch::from_ref(&*model_provider);
        match self
            .model_call_gate
            .run(
                provider_name,
                &probe_model_name,
                Box::pin(dispatcher.chat_with_system(
                    Some("Respond with OK."),
                    "ping",
                    &probe_model_name,
                    probe_temperature,
                )),
            )
            .await
        {
            ToolModelCallOutcome::Completed(Ok(_)) => (),
            ToolModelCallOutcome::Completed(Err(error)) => {
                return Err(ProbeFailure::Request {
                    model: probe_model_name,
                    error,
                });
            }
            ToolModelCallOutcome::Refused(error) => {
                return Err(ProbeFailure::Refused {
                    model: probe_model_name,
                    error,
                });
            }
            ToolModelCallOutcome::Stopped { call, stop } => {
                return Err(ProbeFailure::Stopped {
                    model: probe_model_name,
                    call,
                    stop,
                });
            }
        }

        Ok(())
    }

    async fn handle_upsert_scenario(&self, args: &Value) -> anyhow::Result<ToolResult> {
        Self::validate_scenario_required_strings(args)?;
        let hint = Self::parse_non_empty_string(args, "hint")?;
        let model_provider = Self::parse_non_empty_string(args, "model_provider")?;
        let model = Self::parse_non_empty_string(args, "model")?;
        let api_key_update = Self::parse_optional_string_update(args, "api_key")?;

        let keywords_update = if let Some(raw) = args.get("keywords") {
            Some(Self::parse_string_list(raw, "keywords")?)
        } else {
            None
        };
        let patterns_update = if let Some(raw) = args.get("patterns") {
            Some(Self::parse_string_list(raw, "patterns")?)
        } else {
            None
        };
        let min_length_update = Self::parse_optional_usize_update(args, "min_length")?;
        let max_length_update = Self::parse_optional_usize_update(args, "max_length")?;
        let priority_update = Self::parse_optional_i32_update(args, "priority")?;
        let classification_enabled = Self::parse_optional_bool(args, "classification_enabled")?;

        let should_touch_rule = classification_enabled.is_some()
            || keywords_update.is_some()
            || patterns_update.is_some()
            || !matches!(min_length_update, MaybeSet::Unset)
            || !matches!(max_length_update, MaybeSet::Unset)
            || !matches!(priority_update, MaybeSet::Unset);

        let mut cfg = self.load_config_without_env()?;

        let existing_route = cfg
            .model_routes
            .iter()
            .find(|route| route.hint == hint)
            .cloned();

        let mut next_route = existing_route.unwrap_or(ModelRouteConfig {
            hint: hint.clone(),
            model_provider: model_provider.clone(),
            model: model.clone(),
            api_key: None,
        });

        next_route.hint = hint.clone();
        next_route.model_provider = model_provider;
        next_route.model = model;

        match api_key_update {
            MaybeSet::Set(api_key) => next_route.api_key = Some(api_key),
            MaybeSet::Null => next_route.api_key = None,
            MaybeSet::Unset => {}
        }

        cfg.model_routes.retain(|route| route.hint != hint);
        cfg.model_routes.push(next_route);
        Self::normalize_and_sort_routes(&mut cfg.model_routes);

        if should_touch_rule {
            if matches!(classification_enabled, Some(false)) {
                cfg.query_classification
                    .rules
                    .retain(|rule| rule.hint != hint);
            } else {
                let existing_rule = cfg
                    .query_classification
                    .rules
                    .iter()
                    .find(|rule| rule.hint == hint)
                    .cloned();

                let mut next_rule = existing_rule.unwrap_or_else(|| ClassificationRule {
                    hint: hint.clone(),
                    ..ClassificationRule::default()
                });

                if let Some(keywords) = keywords_update {
                    next_rule.keywords = keywords;
                }
                if let Some(patterns) = patterns_update {
                    next_rule.patterns = patterns;
                }

                match min_length_update {
                    MaybeSet::Set(value) => next_rule.min_length = Some(value),
                    MaybeSet::Null => next_rule.min_length = None,
                    MaybeSet::Unset => {}
                }

                match max_length_update {
                    MaybeSet::Set(value) => next_rule.max_length = Some(value),
                    MaybeSet::Null => next_rule.max_length = None,
                    MaybeSet::Unset => {}
                }

                match priority_update {
                    MaybeSet::Set(value) => next_rule.priority = value,
                    MaybeSet::Null => next_rule.priority = 0,
                    MaybeSet::Unset => {}
                }

                if matches!(classification_enabled, Some(true)) {
                    Self::ensure_rule_defaults(&mut next_rule, &hint);
                }

                if !Self::has_rule_matcher(&next_rule) {
                    anyhow::bail!(
                        "Classification rule for hint '{hint}' has no matching criteria. Provide keywords/patterns or set min_length/max_length."
                    );
                }

                cfg.query_classification
                    .rules
                    .retain(|rule| rule.hint != hint);
                cfg.query_classification.rules.push(next_rule);
            }
        }

        Self::normalize_and_sort_rules(&mut cfg.query_classification.rules);
        cfg.query_classification.enabled = !cfg.query_classification.rules.is_empty();

        cfg.save().await?;

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": "Scenario route upserted",
                "hint": hint,
                "config": Self::snapshot(&cfg),
            }))?
            .into(),
            error: None,
        })
    }

    async fn handle_remove_scenario(&self, args: &Value) -> anyhow::Result<ToolResult> {
        let hint = Self::parse_non_empty_string(args, "hint")?;
        let remove_classification = args
            .get("remove_classification")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let mut cfg = self.load_config_without_env()?;

        let before_routes = cfg.model_routes.len();
        cfg.model_routes.retain(|route| route.hint != hint);
        let routes_removed = before_routes.saturating_sub(cfg.model_routes.len());

        let mut rules_removed = 0usize;
        if remove_classification {
            let before_rules = cfg.query_classification.rules.len();
            cfg.query_classification
                .rules
                .retain(|rule| rule.hint != hint);
            rules_removed = before_rules.saturating_sub(cfg.query_classification.rules.len());
        }

        if routes_removed == 0 && rules_removed == 0 {
            anyhow::bail!("No scenario found for hint '{hint}'");
        }

        Self::normalize_and_sort_routes(&mut cfg.model_routes);
        Self::normalize_and_sort_rules(&mut cfg.query_classification.rules);
        cfg.query_classification.enabled = !cfg.query_classification.rules.is_empty();

        cfg.save().await?;

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": "Scenario removed",
                "hint": hint,
                "routes_removed": routes_removed,
                "classification_rules_removed": rules_removed,
                "config": Self::snapshot(&cfg),
            }))?
            .into(),
            error: None,
        })
    }

    async fn handle_upsert_agent(&self, args: &Value) -> anyhow::Result<ToolResult> {
        let name = Self::parse_non_empty_string(args, "name")?;
        let model_provider = Self::parse_non_empty_string(args, "model_provider")?;
        let provider_ref_parts = model_provider.split_once('.');
        let model = if provider_ref_parts.is_some() {
            if args.get("model").is_some() {
                anyhow::bail!(
                    "'model' cannot be supplied when reusing a configured model provider ref"
                );
            }
            None
        } else {
            Some(Self::parse_non_empty_string(args, "model")?)
        };
        let api_key_update = if provider_ref_parts.is_some() {
            if args.get("api_key").is_some() {
                anyhow::bail!(
                    "'api_key' cannot be supplied when reusing a configured model provider ref"
                );
            }
            MaybeSet::Unset
        } else {
            Self::parse_optional_string_update(args, "api_key")?
        };
        let temperature_update = if provider_ref_parts.is_some() {
            if args.get("temperature").is_some() {
                anyhow::bail!(
                    "'temperature' cannot be supplied when reusing a configured model provider ref"
                );
            }
            MaybeSet::Unset
        } else {
            Self::parse_optional_f64_update(args, "temperature")?
        };
        let max_depth_update = Self::parse_optional_u32_update(args, "max_depth")?;
        let max_iterations_update = Self::parse_optional_usize_update(args, "max_iterations")?;
        let agentic_update = Self::parse_optional_bool(args, "agentic")?;

        let allowed_tools_update = match args.get("allowed_tools") {
            None => MaybeSet::Unset,
            Some(raw) if raw.is_null() => MaybeSet::Null,
            Some(raw) => MaybeSet::Set(Self::parse_string_list(raw, "allowed_tools")?),
        };

        let deny_all_tools_update = Self::parse_optional_bool(args, "deny_all_tools")?;
        if deny_all_tools_update == Some(true)
            && let MaybeSet::Set(tools) = &allowed_tools_update
            && !tools.is_empty()
        {
            anyhow::bail!(
                "'deny_all_tools' cannot be combined with a non-empty 'allowed_tools' list: deny_all_tools denies every tool, while allowed_tools = [] alone means unrestricted"
            );
        }

        let delegate_same_risk_profile_update =
            Self::parse_optional_bool(args, "delegate_same_risk_profile")?;
        let delegates_update = if let Some(raw) = args.get("delegates") {
            Some(Self::parse_delegate_targets(raw, "delegates")?)
        } else {
            None
        };

        let risk_update_requested =
            !matches!(&allowed_tools_update, MaybeSet::Unset) || deny_all_tools_update.is_some();
        let runtime_update_requested = !matches!(&max_depth_update, MaybeSet::Unset)
            || !matches!(&max_iterations_update, MaybeSet::Unset)
            || agentic_update.is_some();
        let delegates_update_requested = delegates_update.is_some();

        zeroclaw_config::migration::ensure_disk_at_current_version(&self.config.config_path)?;
        let mut cfg = self.load_config_without_env()?;
        let existing_agent = cfg.agents.get(&name).cloned();

        // Validate the provider route before mutating any provider, profile, or agent state.
        let agent_model_provider_ref = if let Some((family, alias)) = provider_ref_parts {
            if !zeroclaw_config::providers::ModelProviders::slot_names().contains(&family) {
                Self::reject_unknown_model_provider_family(family, &name)?;
            }
            if cfg.providers.models.find(family, alias).is_none() {
                anyhow::bail!(
                    "model_provider ref `{model_provider}` is not configured in ModelProviders"
                );
            }
            model_provider.clone()
        } else {
            if !zeroclaw_config::providers::ModelProviders::slot_names()
                .contains(&model_provider.as_str())
            {
                Self::reject_unknown_model_provider_family(&model_provider, &name)?;
            }
            format!("{model_provider}.{name}")
        };

        // Validate all bounded updates before mutating the loaded config.
        if let MaybeSet::Set(value) = &temperature_update
            && !(0.0..=2.0).contains(value)
        {
            anyhow::bail!("'temperature' must be between 0.0 and 2.0");
        }
        if let MaybeSet::Set(iters) = &max_iterations_update
            && *iters == 0
        {
            anyhow::bail!("'max_iterations' must be greater than 0");
        }
        if let MaybeSet::Set(depth) = &max_depth_update
            && *depth == 0
        {
            anyhow::bail!("'max_depth' must be greater than 0");
        }

        let mut risk_profile_update = None;
        let mut risk_profile_is_new = false;
        let next_risk_profile = if let Some(agent) = existing_agent.as_ref() {
            let stored_current = agent.risk_profile.as_str();
            let current = stored_current.trim();
            if risk_update_requested {
                let mut profile = cfg.risk_profiles.get(current).cloned().ok_or_else(|| {
                    anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                        "tool-model-routing-config-error-missing-risk-profile",
                        &[("agent", &name), ("profile", current)],
                    ))
                })?;

                if current == name {
                    if Self::risk_profile_is_shared(&cfg, current, &name) {
                        anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                            "tool-model-routing-config-error-shared-risk-profile",
                            &[("profile", current)],
                        ));
                    }
                } else if cfg.risk_profiles.contains_key(&name) {
                    anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                        "tool-model-routing-config-error-risk-profile-collision",
                        &[("agent", &name), ("profile", &name)],
                    ));
                } else {
                    risk_profile_is_new = true;
                }

                match &allowed_tools_update {
                    MaybeSet::Set(tools) => {
                        profile.allowed_tools = tools.clone();
                        profile.deny_all_tools = false;
                    }
                    MaybeSet::Null => {
                        profile.allowed_tools.clear();
                        profile.deny_all_tools = false;
                    }
                    MaybeSet::Unset => {}
                }
                if let Some(deny_all) = deny_all_tools_update {
                    profile.deny_all_tools = deny_all;
                    if deny_all {
                        profile.allowed_tools.clear();
                    }
                }
                risk_profile_update = Some(profile);
                name.clone()
            } else {
                stored_current.to_string()
            }
        } else {
            let profile_exists = cfg.risk_profiles.contains_key(&name);
            if risk_update_requested && Self::risk_profile_is_shared(&cfg, &name, &name) {
                anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                    "tool-model-routing-config-error-shared-risk-profile",
                    &[("profile", &name)],
                ));
            }

            if risk_update_requested || !profile_exists {
                let mut profile = cfg.risk_profiles.get(&name).cloned().unwrap_or_default();
                match &allowed_tools_update {
                    MaybeSet::Set(tools) => {
                        profile.allowed_tools = tools.clone();
                        profile.deny_all_tools = false;
                    }
                    MaybeSet::Null => {
                        profile.allowed_tools.clear();
                        profile.deny_all_tools = false;
                    }
                    MaybeSet::Unset => {}
                }
                if let Some(deny_all) = deny_all_tools_update {
                    profile.deny_all_tools = deny_all;
                    if deny_all {
                        profile.allowed_tools.clear();
                    }
                }
                risk_profile_is_new = !profile_exists;
                risk_profile_update = Some(profile);
            }
            name.clone()
        };

        let mut runtime_profile_update = None;
        let mut runtime_profile_is_new = false;
        let next_runtime_profile = if let Some(agent) = existing_agent.as_ref() {
            let stored_current = agent.runtime_profile.as_str();
            let current = stored_current.trim();
            if runtime_update_requested {
                let mut profile = cfg.runtime_profiles.get(current).cloned().ok_or_else(|| {
                    anyhow::Error::msg(crate::i18n::get_required_tool_string_with_args(
                        "tool-model-routing-config-error-missing-runtime-profile",
                        &[("agent", &name), ("profile", current)],
                    ))
                })?;

                if current == name {
                    if Self::runtime_profile_is_shared(&cfg, current, &name) {
                        anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                            "tool-model-routing-config-error-shared-runtime-profile",
                            &[("profile", current)],
                        ));
                    }
                } else if cfg.runtime_profiles.contains_key(&name) {
                    anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                        "tool-model-routing-config-error-runtime-profile-collision",
                        &[("agent", &name), ("profile", &name)],
                    ));
                } else {
                    runtime_profile_is_new = true;
                }

                if let Some(agentic) = agentic_update {
                    profile.agentic = agentic;
                }
                match &max_iterations_update {
                    MaybeSet::Set(iters) => profile.max_tool_iterations = *iters,
                    MaybeSet::Null => profile.max_tool_iterations = DEFAULT_AGENT_MAX_ITERATIONS,
                    MaybeSet::Unset => {}
                }
                match &max_depth_update {
                    MaybeSet::Set(depth) => profile.max_delegation_depth = *depth,
                    MaybeSet::Null => profile.max_delegation_depth = DEFAULT_AGENT_MAX_DEPTH,
                    MaybeSet::Unset => {}
                }
                runtime_profile_update = Some(profile);
                name.clone()
            } else {
                stored_current.to_string()
            }
        } else {
            let profile_exists = cfg.runtime_profiles.contains_key(&name);
            if runtime_update_requested && Self::runtime_profile_is_shared(&cfg, &name, &name) {
                anyhow::bail!(crate::i18n::get_required_tool_string_with_args(
                    "tool-model-routing-config-error-shared-runtime-profile",
                    &[("profile", &name)],
                ));
            }

            if runtime_update_requested || !profile_exists {
                let mut profile = cfg.runtime_profiles.get(&name).cloned().unwrap_or_default();
                if let Some(agentic) = agentic_update {
                    profile.agentic = agentic;
                }
                match &max_iterations_update {
                    MaybeSet::Set(iters) => profile.max_tool_iterations = *iters,
                    MaybeSet::Null => profile.max_tool_iterations = DEFAULT_AGENT_MAX_ITERATIONS,
                    MaybeSet::Unset if !profile_exists => {
                        profile.max_tool_iterations = DEFAULT_AGENT_MAX_ITERATIONS
                    }
                    MaybeSet::Unset => {}
                }
                match &max_depth_update {
                    MaybeSet::Set(depth) => profile.max_delegation_depth = *depth,
                    MaybeSet::Null => profile.max_delegation_depth = DEFAULT_AGENT_MAX_DEPTH,
                    MaybeSet::Unset if !profile_exists => {
                        profile.max_delegation_depth = DEFAULT_AGENT_MAX_DEPTH
                    }
                    MaybeSet::Unset => {}
                }
                runtime_profile_is_new = !profile_exists;
                runtime_profile_update = Some(profile);
            }
            name.clone()
        };

        // Bare families synthesize providers.models[family][agent] from inline params.
        if let Some(model) = model {
            let provider_is_new = cfg.providers.models.find(&model_provider, &name).is_none();
            let provider_entry = cfg
                .providers
                .models
                .ensure(&model_provider, &name)
                .ok_or_else(|| {
                    anyhow::Error::msg(format!(
                        "unknown model_provider type `{model_provider}`. no typed slot in ModelProviders"
                    ))
                })?;
            provider_entry.model = Some(model);
            match &api_key_update {
                MaybeSet::Set(v) => provider_entry.api_key = Some(v.clone()),
                MaybeSet::Null => provider_entry.api_key = None,
                MaybeSet::Unset => {}
            }
            match &temperature_update {
                MaybeSet::Set(value) => provider_entry.temperature = Some(*value),
                MaybeSet::Null => provider_entry.temperature = None,
                MaybeSet::Unset => {}
            }

            if provider_is_new {
                cfg.mark_dirty(&format!("providers.models.{model_provider}.{name}"));
            } else {
                cfg.mark_dirty(&format!("providers.models.{model_provider}.{name}.model"));
                if !matches!(&api_key_update, MaybeSet::Unset) {
                    cfg.mark_dirty(&format!("providers.models.{model_provider}.{name}.api_key"));
                }
                if !matches!(&temperature_update, MaybeSet::Unset) {
                    cfg.mark_dirty(&format!(
                        "providers.models.{model_provider}.{name}.temperature"
                    ));
                }
            }
        }

        if let Some(profile) = risk_profile_update {
            if risk_profile_is_new {
                Self::mark_serialized_profile_leaves(
                    &mut cfg,
                    &format!("risk_profiles.{name}"),
                    &profile,
                )?;
            } else {
                if !matches!(&allowed_tools_update, MaybeSet::Unset) {
                    cfg.mark_dirty(&format!("risk_profiles.{name}.allowed_tools"));
                    cfg.mark_dirty(&format!("risk_profiles.{name}.deny_all_tools"));
                }
                if deny_all_tools_update.is_some() {
                    cfg.mark_dirty(&format!("risk_profiles.{name}.deny_all_tools"));
                    if deny_all_tools_update == Some(true) {
                        cfg.mark_dirty(&format!("risk_profiles.{name}.allowed_tools"));
                    }
                }
            }
            cfg.risk_profiles.insert(name.clone(), profile);
        }

        if let Some(profile) = runtime_profile_update {
            if runtime_profile_is_new {
                Self::mark_serialized_profile_leaves(
                    &mut cfg,
                    &format!("runtime_profiles.{name}"),
                    &profile,
                )?;
            } else {
                if agentic_update.is_some() {
                    cfg.mark_dirty(&format!("runtime_profiles.{name}.agentic"));
                }
                if !matches!(&max_iterations_update, MaybeSet::Unset) {
                    cfg.mark_dirty(&format!("runtime_profiles.{name}.max_tool_iterations"));
                }
                if !matches!(&max_depth_update, MaybeSet::Unset) {
                    cfg.mark_dirty(&format!("runtime_profiles.{name}.max_delegation_depth"));
                }
            }
            cfg.runtime_profiles.insert(name.clone(), profile);
        }

        let agent_is_new = existing_agent.is_none();
        let next_agent = cfg.agents.entry(name.clone()).or_default();
        next_agent.model_provider = agent_model_provider_ref.into();
        next_agent.risk_profile = next_risk_profile.into();
        next_agent.runtime_profile = next_runtime_profile.into();
        if let Some(same_profile) = delegate_same_risk_profile_update {
            next_agent.delegate_same_risk_profile = same_profile;
        }
        if let Some(delegates) = delegates_update {
            next_agent.delegates = delegates;
        }

        if agent_is_new {
            cfg.mark_dirty(&format!("agents.{name}"));
        } else {
            cfg.mark_dirty(&format!("agents.{name}.model_provider"));
            if risk_update_requested {
                cfg.mark_dirty(&format!("agents.{name}.risk_profile"));
            }
            if runtime_update_requested {
                cfg.mark_dirty(&format!("agents.{name}.runtime_profile"));
            }
            if delegate_same_risk_profile_update.is_some() {
                cfg.mark_dirty(&format!("agents.{name}.delegate_same_risk_profile"));
            }
            if delegates_update_requested {
                cfg.mark_dirty(&format!("agents.{name}.delegates"));
            }
        }

        cfg.save_dirty().await?;

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": "Delegate agent upserted",
                "name": name,
                "config": Self::snapshot(&cfg),
            }))?
            .into(),
            error: None,
        })
    }

    async fn handle_remove_agent(&self, args: &Value) -> anyhow::Result<ToolResult> {
        let name = Self::parse_non_empty_string(args, "name")?;

        let mut cfg = self.load_config_without_env()?;
        if cfg.agents.remove(&name).is_none() {
            anyhow::bail!("No aliased agent found with name '{name}'");
        }

        cfg.save().await?;

        Ok(ToolResult {
            success: true,
            output: serde_json::to_string_pretty(&json!({
                "message": "Aliased agent removed",
                "name": name,
                "config": Self::snapshot(&cfg),
            }))?
            .into(),
            error: None,
        })
    }
}

#[async_trait]
impl Tool for ModelRoutingConfigTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // Saving config changes every agent's later runs, which RPC gates
        // behind `config:update`; the caller's principal does not reach them.
        true
    }

    fn name(&self) -> &str {
        "model_routing_config"
    }

    fn description(&self) -> &str {
        "Manage default model settings, scenario-based model_provider/model routes, classification rules, and aliased agent profiles"
    }

    fn parameters_schema(&self) -> Value {
        let scenario_string_properties: serde_json::Map<String, Value> =
            SCENARIO_REQUIRED_STRING_FIELDS
                .iter()
                .map(|field| {
                    (
                        (*field).to_string(),
                        json!({"type": "string", "minLength": 1, "pattern": "\\S"}),
                    )
                })
                .collect();
        let delegates_schema = json!({
            "description": "Explicit delegate roster. Accepts a comma-separated string, string array, or objects with {agent, mode}; mode is bounded or independent.",
            "oneOf": [
                {"type": "string"},
                {
                    "type": "array",
                    "items": {
                        "oneOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["agent"],
                                "properties": {
                                    "agent": {"type": "string", "minLength": 1},
                                    "mode": {
                                        "type": "string",
                                        "enum": ["bounded", "independent"],
                                        "default": "bounded"
                                    }
                                }
                            }
                        ]
                    }
                }
            ]
        });
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "get",
                        "list_hints",
                        "set_default",
                        "upsert_scenario",
                        "remove_scenario",
                        "upsert_agent",
                        "remove_agent"
                    ],
                    "default": "get"
                },
                "hint": {
                    "type": "string",
                    "description": "Scenario hint name (for example: conversation, coding, reasoning). Required and nonblank for upsert_scenario."
                },
                "model_provider": {
                    "type": "string",
                    "description": "ModelProvider for set_default/upsert_scenario/upsert_agent. Required and nonblank for upsert_scenario."
                },
                "model": {
                    "type": "string",
                    "description": "Model for set_default/upsert_scenario or bare-family upsert_agent; omitted when upsert_agent reuses an existing dotted provider ref. Required and nonblank for upsert_scenario."
                },
                "temperature": {
                    "type": ["number", "null"],
                    "description": "Optional temperature override (0.0-2.0)"
                },
                "api_key": {
                    "type": ["string", "null"],
                    "description": "Optional API key override for scenario route or aliased agent"
                },
                "keywords": {
                    "description": "Classification keywords for upsert_scenario (string or string array)",
                    "oneOf": [
                        {"type": "string"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "patterns": {
                    "description": "Classification literal patterns for upsert_scenario (string or string array)",
                    "oneOf": [
                        {"type": "string"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "min_length": {
                    "type": ["integer", "null"],
                    "minimum": 0,
                    "description": "Optional minimum message length matcher"
                },
                "max_length": {
                    "type": ["integer", "null"],
                    "minimum": 0,
                    "description": "Optional maximum message length matcher"
                },
                "priority": {
                    "type": ["integer", "null"],
                    "description": "Classification priority (higher runs first)"
                },
                "classification_enabled": {
                    "type": "boolean",
                    "description": "When true, upsert classification rule for this hint; false removes it"
                },
                "remove_classification": {
                    "type": "boolean",
                    "description": "When remove_scenario, whether to remove matching classification rule (default true)"
                },
                "name": {
                    "type": "string",
                    "description": "Aliased agent name for upsert_agent/remove_agent"
                },
                "max_depth": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "description": "Delegate max recursion depth. Omit to preserve the current value; null restores the compatibility default of 3. An explicit update isolates an existing agent's runtime profile before mutation."
                },
                "agentic": {
                    "type": "boolean",
                    "description": "Enable tool-call loop mode for aliased agent. Omit to preserve the current value. An explicit update isolates an existing agent's runtime profile before mutation."
                },
                "allowed_tools": {
                    "description": "Risk-profile tool allowlist. Omit to leave the current value and profile reference unchanged; null or [] clears to unrestricted; a nonempty array is the explicit allowlist. An explicit update isolates an existing agent's risk profile before mutation. Use deny_all_tools for an explicit deny-all.",
                    "oneOf": [
                        {"type": "null"},
                        {"type": "string"},
                        {"type": "array", "items": {"type": "string"}}
                    ]
                },
                "deny_all_tools": {
                    "type": "boolean",
                    "description": "Explicit deny-all for the agent's isolated risk profile: no tool may be called. Cannot be combined with a nonempty allowed_tools."
                },
                "max_iterations": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "description": "Maximum tool-call iterations for agentic delegate mode. Omit to preserve the current value; null restores the compatibility default of 10. An explicit update isolates an existing agent's runtime profile before mutation."
                },
                "delegate_same_risk_profile": {
                    "type": "boolean",
                    "description": "Auto-allow delegation to same-risk-profile peers (default true). Set false to restrict reach to the explicit delegates list."
                },
                "delegates": delegates_schema
            },
            "additionalProperties": false,
            // The selector is required so omitted action keeps the read-only get default.
            "if": {
                "required": ["action"],
                "properties": {"action": {"enum": ["upsert_scenario"]}}
            },
            "then": {
                "required": SCENARIO_REQUIRED_STRING_FIELDS,
                "properties": scenario_string_properties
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
            "list_hints" => self.handle_list_hints(),
            "set_default" | "upsert_scenario" | "remove_scenario" | "upsert_agent"
            | "remove_agent" => {
                if let Some(blocked) = self.require_write_access() {
                    return Ok(blocked);
                }

                match action.as_str() {
                    "set_default" => boxed_config_write(|| self.handle_set_default(&args)).await,
                    "upsert_scenario" => Box::pin(self.handle_upsert_scenario(&args)).await,
                    "remove_scenario" => Box::pin(self.handle_remove_scenario(&args)).await,
                    "upsert_agent" => Box::pin(self.handle_upsert_agent(&args)).await,
                    "remove_agent" => Box::pin(self.handle_remove_agent(&args)).await,
                    _ => Err(anyhow::Error::msg(format!(
                        "Unknown model-routing action after validation: {action}"
                    ))),
                }
            }
            _ => anyhow::bail!(
                "Unknown action '{action}'. Valid: get, list_hints, set_default, upsert_scenario, remove_scenario, upsert_agent, remove_agent"
            ),
        };

        match result {
            Ok(outcome) => Ok(outcome),
            Err(error) if error.is::<GoalChildOperationError>() => Err(error),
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
    use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig, RuntimeProfileConfig};

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    struct MarkedProbeStop {
        non_retryable: bool,
    }

    struct ProbeRefusal {
        marked: bool,
    }

    #[async_trait]
    impl ToolModelCallGate for ProbeRefusal {
        async fn run(
            &self,
            _provider_ref: &str,
            _model: &str,
            _call: crate::model_call::ToolModelCallFuture<'_>,
        ) -> ToolModelCallOutcome {
            let error = anyhow::Error::msg("probe admission refused");
            ToolModelCallOutcome::Refused(if self.marked {
                error.context(GoalChildOperationError)
            } else {
                error
            })
        }
    }

    #[async_trait]
    impl ToolModelCallGate for MarkedProbeStop {
        async fn run(
            &self,
            _provider_ref: &str,
            _model: &str,
            _call: crate::model_call::ToolModelCallFuture<'_>,
        ) -> ToolModelCallOutcome {
            ToolModelCallOutcome::Stopped {
                call: ToolModelCallDisposition::Failed {
                    non_retryable: self.non_retryable,
                },
                stop: anyhow::Error::msg("probe test cause").context(GoalChildOperationError),
            }
        }
    }

    #[tokio::test]
    async fn marked_probe_stop_propagates_through_execute_and_restores_settings() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let mut cfg = (*test_config(&tmp).await).clone();
        let entry = cfg
            .providers
            .models
            .ensure("openai", "goal_probe_test")
            .unwrap();
        entry.api_key = Some("synthetic-test-key".to_string());
        entry.model = Some("original-model".to_string());
        entry.uri = Some("https://example.invalid/v1".to_string());
        cfg.save().await.unwrap();
        let tool = ModelRoutingConfigTool::new(Arc::new(cfg), test_security())
            .with_model_call_gate(Arc::new(MarkedProbeStop {
                non_retryable: true,
            }));
        let error = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "openai.goal_probe_test",
                "model": "replacement-model"
            }))
            .await
            .expect_err("marked Goal stop must remain an error");
        assert!(error.is::<GoalChildOperationError>());
        assert_eq!(error.to_string(), "Goal foreground child operation failed");
        let chain = format!("{error:#}");
        assert!(chain.contains("previous settings were restored"));
        assert!(chain.contains("probe test cause"));
        let saved =
            read_saved_provider_entry(&tmp.path().join("config.toml"), "openai", "goal_probe_test")
                .unwrap();
        assert_eq!(saved.model.as_deref(), Some("original-model"));
    }

    #[tokio::test]
    async fn retryable_marked_probe_stop_keeps_settings_and_original_cause() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let mut cfg = (*test_config(&tmp).await).clone();
        let entry = cfg
            .providers
            .models
            .ensure("openai", "goal_probe_retry")
            .unwrap();
        entry.api_key = Some("synthetic-test-key".to_string());
        entry.model = Some("original-model".to_string());
        entry.uri = Some("https://example.invalid/v1".to_string());
        cfg.save().await.unwrap();
        let tool = ModelRoutingConfigTool::new(Arc::new(cfg), test_security())
            .with_model_call_gate(Arc::new(MarkedProbeStop {
                non_retryable: false,
            }));
        let error = tool.execute(json!({
            "action": "set_default", "model_provider": "openai.goal_probe_retry", "model": "replacement-model"
        })).await.expect_err("marked Goal stop must remain an error");
        assert!(error.is::<GoalChildOperationError>());
        let chain = format!("{error:#}");
        assert!(chain.contains("saved change was kept"));
        assert!(chain.contains("probe test cause"));
        let saved = read_saved_provider_entry(
            &tmp.path().join("config.toml"),
            "openai",
            "goal_probe_retry",
        )
        .unwrap();
        assert_eq!(saved.model.as_deref(), Some("replacement-model"));
    }

    #[tokio::test]
    async fn probe_refusal_keeps_settings_and_preserves_marked_error() {
        let _env_guard = env_override_test_lock().await;
        for marked in [false, true] {
            let tmp = TempDir::new().unwrap();
            let mut cfg = (*test_config(&tmp).await).clone();
            let entry = cfg
                .providers
                .models
                .ensure("openai", "goal_probe_refused")
                .unwrap();
            entry.api_key = Some("synthetic-test-key".to_string());
            entry.model = Some("original-model".to_string());
            entry.uri = Some("https://example.invalid/v1".to_string());
            cfg.save().await.unwrap();
            let tool = ModelRoutingConfigTool::new(Arc::new(cfg), test_security())
                .with_model_call_gate(Arc::new(ProbeRefusal { marked }));
            let result = tool.execute(json!({
                "action": "set_default", "model_provider": "openai.goal_probe_refused", "model": "replacement-model"
            })).await;
            if marked {
                let error = result.expect_err("marked refusal must stop the Goal");
                assert!(error.is::<GoalChildOperationError>());
                let chain = format!("{error:#}");
                assert!(chain.contains("was not admitted; the saved change was kept"));
                assert!(chain.contains("probe admission refused"));
            } else {
                let result = result.expect("unmarked refusal remains a tool result");
                assert!(!result.success);
                let expected = crate::i18n::get_required_tool_string_with_args(
                    "tool-model-routing-config-error-probe-not-admitted",
                    &[("alias", "openai.goal_probe_refused")],
                );
                assert_eq!(result.error.as_deref(), Some(expected.as_str()));
            }
            let saved = read_saved_provider_entry(
                &tmp.path().join("config.toml"),
                "openai",
                "goal_probe_refused",
            )
            .unwrap();
            assert_eq!(saved.model.as_deref(), Some("replacement-model"));
        }
    }

    fn readonly_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    async fn test_config(tmp: &TempDir) -> Arc<Config> {
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        config.save().await.unwrap();
        // This value just wrote the file; mirror load_or_init's fresh-init
        // provenance so tests that edit a clone can save it over the seed.
        config.loaded_from = Some(config.config_path.clone());
        Arc::new(config)
    }

    fn read_saved_provider_entry(
        cfg_path: &std::path::Path,
        family: &str,
        alias: &str,
    ) -> Option<zeroclaw_config::schema::ModelProviderConfig> {
        let contents = std::fs::read_to_string(cfg_path).ok()?;
        let cfg = zeroclaw_config::migration::migrate_to_current(&contents).ok()?;
        cfg.providers.models.find(family, alias).cloned()
    }

    #[tokio::test]
    async fn model_routing_config_requires_an_unrestricted_principal() {
        let tmp = TempDir::new().unwrap();
        let tool = ModelRoutingConfigTool::new(test_config(&tmp).await, test_security());
        assert!(tool.requires_unrestricted_principal());
    }

    #[test]
    fn scenario_requirements_reach_cleaned_schema_and_tool_prompt() {
        let tool = ModelRoutingConfigTool::new(Arc::new(Config::default()), test_security());
        let spec = tool.spec();
        let openai =
            zeroclaw_api::schema::SchemaCleanr::clean_for_openai((*spec.parameters).clone());
        let anthropic =
            zeroclaw_api::schema::SchemaCleanr::clean_for_anthropic((*spec.parameters).clone());
        let gemini =
            zeroclaw_api::schema::SchemaCleanr::clean_for_gemini((*spec.parameters).clone());

        assert_eq!(gemini["type"], "object");
        assert!(gemini.get("properties").is_some());
        assert_eq!(
            zeroclaw_api::schema::SchemaCleanr::clean_for_gemini(gemini.clone()),
            gemini,
            "cleaning for Gemini must be idempotent"
        );
        fn assert_no_unsupported_gemini_keywords(value: &serde_json::Value, path: &str) {
            if let Some(obj) = value.as_object() {
                for (key, child) in obj {
                    assert!(
                        ![
                            "if",
                            "then",
                            "else",
                            "dependentRequired",
                            "dependentSchemas",
                            "dependencies",
                            "additionalProperties",
                        ]
                        .contains(&key.as_str()),
                        "unexpected Gemini-unsupported keyword {key} at {path}"
                    );
                    if ["allOf", "anyOf", "oneOf"].contains(&key.as_str())
                        && let Some(items) = child.as_array()
                    {
                        assert!(!items.is_empty(), "empty combinator {key} left at {path}");
                        for (idx, item) in items.iter().enumerate() {
                            assert!(
                                item.as_object().is_none_or(|m| !m.is_empty()),
                                "empty subschema left in {key}[{idx}] at {path}"
                            );
                        }
                    }
                    if key == "properties"
                        && let Some(props) = child.as_object()
                    {
                        for (prop_name, prop_schema) in props {
                            assert_no_unsupported_gemini_keywords(
                                prop_schema,
                                &format!("{path}.properties.{prop_name}"),
                            );
                        }
                        continue;
                    }
                    assert_no_unsupported_gemini_keywords(child, &format!("{path}.{key}"));
                }
            } else if let Some(items) = value.as_array() {
                for (idx, item) in items.iter().enumerate() {
                    assert_no_unsupported_gemini_keywords(item, &format!("{path}[{idx}]"));
                }
            }
        }
        assert_no_unsupported_gemini_keywords(&gemini, "$");

        for schema in [spec.parameters.as_ref(), &openai, &anthropic] {
            assert_eq!(schema["type"], "object");
            assert!(schema.get("required").is_none());
            for composition in ["allOf", "anyOf", "oneOf"] {
                assert!(schema.get(composition).is_none());
            }
            assert_eq!(schema["if"]["required"], json!(["action"]));
            assert_eq!(
                schema["if"]["properties"]["action"]["enum"],
                json!(["upsert_scenario"])
            );
            assert_eq!(
                schema["then"]["required"],
                json!(["hint", "model_provider", "model"])
            );
            for field in ["hint", "model_provider", "model"] {
                assert_eq!(
                    schema["then"]["properties"][field],
                    json!({"type": "string", "minLength": 1, "pattern": "\\S"})
                );
            }
        }

        let parameters = serde_json::to_string(&spec.parameters).unwrap();
        let prompt = zeroclaw_api::model_provider::build_tool_instructions_text(&[spec]);
        assert!(prompt.contains(&format!("Parameters: `{parameters}`")));
    }

    #[tokio::test]
    async fn invalid_scenario_reports_all_required_strings_without_mutation() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let original = fs::read(&config.config_path).unwrap();
        let tool = ModelRoutingConfigTool::new(config.clone(), test_security());

        for (args, invalid) in [
            (
                json!({"action": "upsert_scenario"}),
                "hint, model_provider, model",
            ),
            (
                json!({"action": "upsert_scenario", "hint": null, "model_provider": 42, "model": " \t\n"}),
                "hint, model_provider, model",
            ),
            (
                json!({"action": "upsert_scenario", "hint": "coding"}),
                "model_provider, model",
            ),
            (
                json!({"action": "upsert_scenario", "hint": "coding", "model_provider": "openai", "model": "\u{2003}"}),
                "model",
            ),
        ] {
            let result = tool.execute(args).await.unwrap();
            assert!(!result.success);
            let error = result.error.unwrap();
            assert!(error.contains("Supply nonempty strings for: hint, model_provider, model."));
            assert!(error.contains(&format!(
                "Fix missing, non-string, or blank fields: {invalid}."
            )));
            assert_eq!(fs::read(&config.config_path).unwrap(), original);
        }

        // No file exists at this path. Invalid arguments must win over a config-read error.
        let missing_config = Config {
            config_path: tmp.path().join("missing.toml"),
            ..Config::default()
        };
        let tool = ModelRoutingConfigTool::new(Arc::new(missing_config), test_security());
        let result = tool
            .execute(json!({"action": "upsert_scenario"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap()
                .contains("Invalid upsert_scenario arguments.")
        );
    }

    #[tokio::test]
    async fn scenario_requirements_do_not_change_read_or_partial_default_calls() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let config = test_config(&tmp).await;
        let tool = ModelRoutingConfigTool::new(config.clone(), test_security());
        let implicit_get = tool.execute(json!({})).await.unwrap();
        let explicit_get = tool.execute(json!({"action": "get"})).await.unwrap();
        assert!(implicit_get.success);
        assert_eq!(implicit_get.output, explicit_get.output);
        assert!(
            tool.execute(json!({"action": "list_hints"}))
                .await
                .unwrap()
                .success
        );

        let result = tool
            .execute(json!({"action": "set_default", "temperature": 0.3}))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
    }

    /// Mount the OpenAI-shaped `404 model_not_found` rejection the composed
    /// unavailable-model regressions drive through `set_default`.
    async fn mount_model_not_found(server: &wiremock::MockServer, model: &str) {
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {
                    "message": format!(
                        "The model `{model}` does not exist or you do not have access to it."
                    ),
                    "type": "invalid_request_error",
                    "param": "model",
                    "code": "model_not_found"
                }
            })))
            .mount(server)
            .await;
    }

    async fn env_override_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
        use std::sync::OnceLock;
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    /// Panic-safe owner for one process-wide environment mutation. Requiring
    /// the shared lock guard at construction keeps writers and every
    /// environment-reading model probe in the same serialized test domain.
    struct TestEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl TestEnvVar {
        fn set(
            _env_lock: &tokio::sync::MutexGuard<'static, ()>,
            key: &'static str,
            value: &str,
        ) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: all tests that read or mutate the model-routing
            // environment hold `env_override_test_lock`; Drop restores the
            // exact prior process value before that lock is released.
            unsafe { std::env::set_var(key, value) };
            Self { key, previous }
        }
    }

    impl Drop for TestEnvVar {
        fn drop(&mut self) {
            // SAFETY: this guard is declared after the shared lock guard, so
            // Rust drops it first while the model-routing environment remains
            // exclusively owned by this test.
            unsafe {
                if let Some(previous) = self.previous.take() {
                    std::env::set_var(self.key, previous);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    #[tokio::test]
    async fn set_default_updates_provider_model_and_temperature() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "moonshot",
                "model": "moonshot-v1-8k",
                "temperature": 0.2
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let entry = read_saved_provider_entry(&cfg_path, "moonshot", "default")
            .expect("set_default must materialize the moonshot.default slot");
        assert_eq!(entry.model.as_deref(), Some("moonshot-v1-8k"));
        assert_eq!(entry.temperature, Some(0.2));
    }

    #[tokio::test]
    async fn upsert_scenario_creates_route_and_rule() {
        let tmp = TempDir::new().unwrap();
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let result = tool
            .execute(json!({
                "action": "upsert_scenario",
                "hint": "coding",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "classification_enabled": true,
                "keywords": ["code", "bug", "refactor"],
                "patterns": ["```"],
                "priority": 50
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        assert!(get_result.success);
        let output: Value = serde_json::from_str(&get_result.output).unwrap();

        assert_eq!(output["query_classification"]["enabled"], json!(true));

        let scenarios = output["scenarios"].as_array().unwrap();
        assert!(scenarios.iter().any(|item| {
            item["hint"] == json!("coding")
                && item["model_provider"] == json!("openai")
                && item["model"] == json!("gpt-5.3-codex")
        }));
    }

    #[tokio::test]
    async fn remove_scenario_also_removes_rule() {
        let tmp = TempDir::new().unwrap();
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let _ = tool
            .execute(json!({
                "action": "upsert_scenario",
                "hint": "coding",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "classification_enabled": true,
                "keywords": ["code"]
            }))
            .await
            .unwrap();

        let removed = tool
            .execute(json!({
                "action": "remove_scenario",
                "hint": "coding"
            }))
            .await
            .unwrap();
        assert!(removed.success, "{:?}", removed.error);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        let output: Value = serde_json::from_str(&get_result.output).unwrap();
        assert_eq!(output["query_classification"]["enabled"], json!(false));
        assert!(output["scenarios"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn upsert_and_remove_delegate_agent() {
        let tmp = TempDir::new().unwrap();
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let upsert = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "agentic": true,
                "allowed_tools": ["file_read", "file_write", "shell"],
                "max_iterations": 6
            }))
            .await
            .unwrap();
        assert!(upsert.success, "{:?}", upsert.error);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        let output: Value = serde_json::from_str(&get_result.output).unwrap();
        // V3 surfaces the dotted alias ref on the agent. The actual model
        // string lives under model_providers.openai.coder (synthesized
        // from the `model` upsert arg).
        assert_eq!(
            output["agents"]["coder"]["model_provider"],
            json!("openai.coder")
        );
        assert_eq!(output["agents"]["coder"]["risk_profile"], json!("coder"));
        assert_eq!(output["agents"]["coder"]["runtime_profile"], json!("coder"));
        assert_eq!(output["agents"]["coder"]["agentic"], json!(true));
        assert_eq!(output["agents"]["coder"]["max_tool_iterations"], json!(6));
        assert_eq!(
            output["agents"]["coder"]["allowed_tools"],
            json!(["file_read", "file_write", "shell"])
        );

        let remove = tool
            .execute(json!({
                "action": "remove_agent",
                "name": "coder"
            }))
            .await
            .unwrap();
        assert!(remove.success, "{:?}", remove.error);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        let output: Value = serde_json::from_str(&get_result.output).unwrap();
        assert!(output["agents"]["coder"].is_null());
    }

    #[tokio::test]
    async fn upsert_agent_provider_only_preserves_profiles_limits_and_toml() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: cfg_path.clone(),
            ..Config::default()
        };
        config.secrets.encrypt = false;

        for (alias, model) in [("oldroute", "old-model"), ("newroute", "new-model")] {
            config
                .providers
                .models
                .ensure("custom", alias)
                .unwrap()
                .model = Some(model.to_string());
        }
        config.risk_profiles.insert(
            "yolo".to_string(),
            RiskProfileConfig {
                level: AutonomyLevel::Full,
                workspace_only: false,
                allowed_tools: vec!["shell".to_string(), "file_read".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.runtime_profiles.insert(
            "unbounded".to_string(),
            RuntimeProfileConfig {
                agentic: true,
                max_tool_iterations: 600,
                max_delegation_depth: 8,
                max_actions_per_hour: u32::MAX,
                max_cost_per_day_cents: u32::MAX,
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.insert(
            "experiment_ox".to_string(),
            AliasedAgentConfig {
                model_provider: "custom.oldroute".into(),
                risk_profile: "yolo".into(),
                runtime_profile: "unbounded".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.save().await.unwrap();

        let serialized = std::fs::read_to_string(&cfg_path).unwrap();
        let with_agent_sentinels = serialized.replacen(
            "[agents.experiment_ox]\n",
            "[agents.experiment_ox]\n# preserve agent comment\noperator_extension = \"keep-me\"\n",
            1,
        );
        assert_ne!(
            serialized, with_agent_sentinels,
            "fixture must locate the agent table"
        );
        let before = with_agent_sentinels;
        std::fs::write(&cfg_path, &before).unwrap();

        let tool = ModelRoutingConfigTool::new(Arc::new(config), test_security());
        let result = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "experiment_ox",
                "model_provider": "custom.newroute"
            }))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);

        let after = std::fs::read_to_string(&cfg_path).unwrap();
        let expected = before.replacen(
            "model_provider = \"custom.oldroute\"",
            "model_provider = \"custom.newroute\"",
            1,
        );
        assert_ne!(before, expected, "fixture must locate the provider ref");
        assert_eq!(after, expected, "only the requested leaf may change");

        let reloaded = zeroclaw_config::migration::migrate_to_current(&after).unwrap();
        let agent = reloaded.agents.get("experiment_ox").unwrap();
        assert_eq!(agent.risk_profile.as_str(), "yolo");
        assert_eq!(agent.runtime_profile.as_str(), "unbounded");
        let runtime = reloaded.runtime_profiles.get("unbounded").unwrap();
        assert!(runtime.agentic);
        assert_eq!(runtime.max_tool_iterations, 600);
        assert_eq!(runtime.max_delegation_depth, 8);
        assert!(!reloaded.risk_profiles.contains_key("experiment_ox"));
        assert!(!reloaded.runtime_profiles.contains_key("experiment_ox"));
    }

    #[tokio::test]
    async fn upsert_agent_isolation_preserves_explicit_empty_security_lists() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: cfg_path.clone(),
            ..Config::default()
        };
        config.secrets.encrypt = false;
        config
            .providers
            .models
            .ensure("custom", "route")
            .unwrap()
            .model = Some("model".to_string());
        config.risk_profiles.insert(
            "restricted".to_string(),
            RiskProfileConfig {
                allowed_commands: Vec::new(),
                auto_approve: Vec::new(),
                ..RiskProfileConfig::default()
            },
        );
        config
            .runtime_profiles
            .insert("runtime".to_string(), RuntimeProfileConfig::default());
        for agent_name in ["coder", "observer"] {
            config.agents.insert(
                agent_name.to_string(),
                AliasedAgentConfig {
                    model_provider: "custom.route".into(),
                    risk_profile: "restricted".into(),
                    runtime_profile: "runtime".into(),
                    ..AliasedAgentConfig::default()
                },
            );
        }
        config.save().await.unwrap();

        let tool = ModelRoutingConfigTool::new(Arc::new(config), test_security());
        let result = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route",
                "deny_all_tools": false
            }))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);

        let saved = std::fs::read_to_string(&cfg_path).unwrap();
        let reloaded = zeroclaw_config::migration::migrate_to_current(&saved).unwrap();
        let coder = reloaded.agents.get("coder").unwrap();
        assert_eq!(coder.risk_profile.as_str(), "coder");
        let isolated = reloaded.risk_profiles.get("coder").unwrap();
        assert!(isolated.allowed_commands.is_empty());
        assert!(isolated.auto_approve.is_empty());
        assert!(saved.contains("allowed_commands = []"));
        assert!(saved.contains("auto_approve = []"));
        assert_eq!(
            reloaded
                .agents
                .get("observer")
                .unwrap()
                .risk_profile
                .as_str(),
            "restricted"
        );
    }

    #[tokio::test]
    async fn upsert_agent_isolates_runtime_profile_and_preserves_omitted_limits() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: cfg_path.clone(),
            ..Config::default()
        };
        config.secrets.encrypt = false;
        config
            .providers
            .models
            .ensure("custom", "route")
            .unwrap()
            .model = Some("model".to_string());
        let original = RuntimeProfileConfig {
            agentic: false,
            max_tool_iterations: 600,
            max_delegation_depth: 8,
            max_actions_per_hour: 42,
            max_cost_per_day_cents: 900,
            ..RuntimeProfileConfig::default()
        };
        config
            .runtime_profiles
            .insert("unbounded".to_string(), original.clone());
        config.agents.insert(
            "coder".to_string(),
            AliasedAgentConfig {
                model_provider: "custom.route".into(),
                runtime_profile: "unbounded".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.save().await.unwrap();

        let tool = ModelRoutingConfigTool::new(Arc::new(config), test_security());
        let result = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route",
                "max_iterations": 700
            }))
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);

        let saved = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        let coder = saved.agents.get("coder").unwrap();
        assert_eq!(coder.runtime_profile.as_str(), "coder");
        let isolated = saved.runtime_profiles.get("coder").unwrap();
        assert_eq!(isolated.max_tool_iterations, 700);
        assert_eq!(isolated.max_delegation_depth, 8);
        assert_eq!(isolated.max_actions_per_hour, 42);
        assert_eq!(isolated.max_cost_per_day_cents, 900);
        let unchanged = saved.runtime_profiles.get("unbounded").unwrap();
        assert_eq!(unchanged.agentic, original.agentic);
        assert_eq!(unchanged.max_tool_iterations, original.max_tool_iterations);
        assert_eq!(
            unchanged.max_delegation_depth,
            original.max_delegation_depth
        );
        assert_eq!(
            unchanged.max_actions_per_hour,
            original.max_actions_per_hour
        );
        assert_eq!(
            unchanged.max_cost_per_day_cents,
            original.max_cost_per_day_cents
        );
    }

    #[tokio::test]
    async fn upsert_agent_rejects_profile_collision_or_shared_mutation_without_mutation() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: cfg_path.clone(),
            ..Config::default()
        };
        config.secrets.encrypt = false;
        config
            .providers
            .models
            .ensure("custom", "route")
            .unwrap()
            .model = Some("model".to_string());
        config
            .risk_profiles
            .insert("shared".to_string(), RiskProfileConfig::default());
        config
            .risk_profiles
            .insert("coder".to_string(), RiskProfileConfig::default());
        config
            .runtime_profiles
            .insert("runtime".to_string(), RuntimeProfileConfig::default());
        config
            .runtime_profiles
            .insert("coder".to_string(), RuntimeProfileConfig::default());
        config.agents.insert(
            "coder".to_string(),
            AliasedAgentConfig {
                model_provider: "custom.route".into(),
                risk_profile: "shared".into(),
                runtime_profile: "runtime".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.save().await.unwrap();
        let before = std::fs::read_to_string(&cfg_path).unwrap();

        let tool = ModelRoutingConfigTool::new(Arc::new(config), test_security());
        let result = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route",
                "allowed_tools": ["file_read"]
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("refusing to overwrite")),
            "{:?}",
            result.error
        );
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), before);

        let runtime_collision = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route",
                "agentic": true
            }))
            .await
            .unwrap();

        assert!(!runtime_collision.success);
        assert!(
            runtime_collision
                .error
                .as_deref()
                .is_some_and(|error| error.contains("refusing to overwrite")),
            "{:?}",
            runtime_collision.error
        );
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), before);

        let shared_tmp = TempDir::new().unwrap();
        let shared_path = shared_tmp.path().join("config.toml");
        let mut shared_config = Config {
            data_dir: shared_tmp.path().join("data"),
            config_path: shared_path.clone(),
            ..Config::default()
        };
        shared_config.secrets.encrypt = false;
        shared_config
            .providers
            .models
            .ensure("custom", "route")
            .unwrap()
            .model = Some("model".to_string());
        shared_config
            .risk_profiles
            .insert("coder".to_string(), RiskProfileConfig::default());
        shared_config
            .runtime_profiles
            .insert("coder".to_string(), RuntimeProfileConfig::default());
        for agent_name in ["coder", "observer"] {
            shared_config.agents.insert(
                agent_name.to_string(),
                AliasedAgentConfig {
                    model_provider: "custom.route".into(),
                    risk_profile: if agent_name == "observer" {
                        " coder ".into()
                    } else {
                        "coder".into()
                    },
                    runtime_profile: if agent_name == "coder" {
                        " coder ".into()
                    } else {
                        "coder".into()
                    },
                    ..AliasedAgentConfig::default()
                },
            );
        }
        shared_config.save().await.unwrap();
        let shared_before = std::fs::read_to_string(&shared_path).unwrap();

        let shared_tool = ModelRoutingConfigTool::new(Arc::new(shared_config), test_security());
        let shared_risk_result = shared_tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route",
                "allowed_tools": ["file_read"]
            }))
            .await
            .unwrap();

        assert!(!shared_risk_result.success);
        assert!(
            shared_risk_result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("shared by another agent")),
            "{:?}",
            shared_risk_result.error
        );
        assert_eq!(
            std::fs::read_to_string(&shared_path).unwrap(),
            shared_before
        );

        let shared_runtime_result = shared_tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route",
                "agentic": true
            }))
            .await
            .unwrap();

        assert!(!shared_runtime_result.success);
        assert!(
            shared_runtime_result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("shared by another agent")),
            "{:?}",
            shared_runtime_result.error
        );
        assert_eq!(
            std::fs::read_to_string(&shared_path).unwrap(),
            shared_before
        );
    }

    #[tokio::test]
    async fn upsert_agent_rejects_legacy_schema_without_mutation() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: cfg_path.clone(),
            ..Config::default()
        };
        config.secrets.encrypt = false;
        config
            .providers
            .models
            .ensure("custom", "route")
            .unwrap()
            .model = Some("model".to_string());
        config.save().await.unwrap();

        let current = std::fs::read_to_string(&cfg_path).unwrap();
        let legacy = current.replacen(
            &format!(
                "schema_version = {}",
                zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
            ),
            "schema_version = 2",
            1,
        );
        assert_ne!(current, legacy, "fixture must downgrade the schema label");
        std::fs::write(&cfg_path, &legacy).unwrap();

        let tool = ModelRoutingConfigTool::new(Arc::new(config), test_security());
        let result = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.route"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.contains("zeroclaw config migrate")),
            "{:?}",
            result.error
        );
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), legacy);
    }

    #[tokio::test]
    async fn upsert_agent_explicit_null_restores_runtime_compatibility_defaults() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let created = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom",
                "model": "model",
                "agentic": true,
                "max_iterations": 600,
                "max_depth": 8
            }))
            .await
            .unwrap();
        assert!(created.success, "{:?}", created.error);

        let reset = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.coder",
                "max_iterations": null,
                "max_depth": null
            }))
            .await
            .unwrap();
        assert!(reset.success, "{:?}", reset.error);

        let saved = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        let runtime = saved.runtime_profiles.get("coder").unwrap();
        assert_eq!(runtime.max_tool_iterations, DEFAULT_AGENT_MAX_ITERATIONS);
        assert_eq!(runtime.max_delegation_depth, DEFAULT_AGENT_MAX_DEPTH);
    }

    #[tokio::test]
    async fn upsert_agent_reuses_configured_dotted_provider_ref() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let provision = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "truefoundry",
                "model_provider": "custom",
                "model": "provider-model",
                "temperature": 0.4
            }))
            .await
            .unwrap();
        assert!(provision.success, "{:?}", provision.error);

        let provider_before = serde_json::to_value(
            read_saved_provider_entry(&cfg_path, "custom", "truefoundry")
                .expect("bare family upsert must create custom.truefoundry"),
        )
        .unwrap();

        let reuse = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.truefoundry",
                "allowed_tools": ["file_read"]
            }))
            .await
            .unwrap();
        assert!(reuse.success, "{:?}", reuse.error);

        let provider_after = serde_json::to_value(
            read_saved_provider_entry(&cfg_path, "custom", "truefoundry")
                .expect("reused provider must remain configured"),
        )
        .unwrap();
        assert_eq!(provider_after, provider_before);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        let output: Value = serde_json::from_str(&get_result.output).unwrap();
        assert_eq!(
            output["agents"]["coder"]["model_provider"],
            json!("custom.truefoundry")
        );
    }

    #[tokio::test]
    async fn upsert_agent_rejects_invalid_provider_requests_without_mutation() {
        let cases = [
            ("unknown family", json!("unknown"), true),
            ("unknown dotted family", json!("unknown.alias"), false),
            ("missing dotted alias", json!("custom.missing"), false),
            ("bare family without model", json!("custom"), false),
        ];

        for (case, model_provider, has_model) in cases {
            let tmp = TempDir::new().unwrap();
            let cfg_path = tmp.path().join("config.toml");
            let tool =
                ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());
            let before = std::fs::read_to_string(&cfg_path).unwrap();

            let mut args = json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": model_provider
            });
            if has_model {
                args["model"] = json!("model");
            }

            let result = tool.execute(args).await.unwrap();
            assert!(!result.success, "{case} unexpectedly succeeded");
            assert_eq!(
                std::fs::read_to_string(&cfg_path).unwrap(),
                before,
                "{case}"
            );

            let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
            let output: Value = serde_json::from_str(&get_result.output).unwrap();
            assert!(output["agents"].as_object().unwrap().is_empty(), "{case}");
            assert!(
                read_saved_provider_entry(&cfg_path, "custom", "missing").is_none(),
                "{case} must not create a provider alias"
            );
        }
    }

    #[tokio::test]
    async fn upsert_agent_rejects_provider_mutations_on_reused_ref() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        for (name, model_provider) in [("truefoundry", "custom"), ("coder", "openai")] {
            let result = tool
                .execute(json!({
                    "action": "upsert_agent",
                    "name": name,
                    "model_provider": model_provider,
                    "model": "original-model"
                }))
                .await
                .unwrap();
            assert!(result.success, "{:?}", result.error);
        }

        let before = std::fs::read_to_string(&cfg_path).unwrap();
        let provider_before = serde_json::to_value(
            read_saved_provider_entry(&cfg_path, "custom", "truefoundry")
                .expect("provider setup must create custom.truefoundry"),
        )
        .unwrap();

        for (field, value) in [
            ("model", json!("replacement-model")),
            ("api_key", json!("replacement-key")),
            ("temperature", json!(1.2)),
        ] {
            let mut args = json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "custom.truefoundry"
            });
            args[field] = value;

            let result = tool.execute(args).await.unwrap();
            assert!(!result.success, "{field} unexpectedly accepted");
            assert_eq!(
                std::fs::read_to_string(&cfg_path).unwrap(),
                before,
                "{field}"
            );
            let provider_after = serde_json::to_value(
                read_saved_provider_entry(&cfg_path, "custom", "truefoundry")
                    .expect("reused provider must remain configured"),
            )
            .unwrap();
            assert_eq!(provider_after, provider_before, "{field}");
        }
    }

    #[tokio::test]
    async fn upsert_agent_allowed_tools_null_and_empty_clear_to_unrestricted() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let upsert = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "allowed_tools": ["shell"]
            }))
            .await
            .unwrap();
        assert!(upsert.success, "{:?}", upsert.error);

        let cfg = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cfg.risk_profiles.get("coder").unwrap().allowed_tools,
            vec!["shell".to_string()]
        );
        assert!(!cfg.risk_profiles.get("coder").unwrap().deny_all_tools);

        let clear = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "allowed_tools": null
            }))
            .await
            .unwrap();
        assert!(clear.success, "{:?}", clear.error);

        let cfg = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        assert!(
            cfg.risk_profiles
                .get("coder")
                .unwrap()
                .allowed_tools
                .is_empty(),
            "null must restore unrestricted"
        );
        assert!(!cfg.risk_profiles.get("coder").unwrap().deny_all_tools);

        let legacy_empty = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "allowed_tools": []
            }))
            .await
            .unwrap();
        assert!(legacy_empty.success, "{:?}", legacy_empty.error);

        let cfg = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        assert!(
            cfg.risk_profiles
                .get("coder")
                .unwrap()
                .allowed_tools
                .is_empty(),
            "[] is the legacy unrestricted state, not deny-all"
        );
        assert!(!cfg.risk_profiles.get("coder").unwrap().deny_all_tools);
    }

    #[tokio::test]
    async fn upsert_agent_deny_all_tools_flag_and_contradiction_check() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let deny = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "deny_all_tools": true
            }))
            .await
            .unwrap();
        assert!(deny.success, "{:?}", deny.error);

        let cfg = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        let risk = cfg.risk_profiles.get("coder").unwrap();
        assert!(risk.deny_all_tools, "deny_all_tools must be stored");
        assert!(
            risk.allowed_tools.is_empty(),
            "deny_all_tools must not leave a stray allowlist behind"
        );

        // Re-allowing via a nonempty list clears the flag.
        let allow = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "allowed_tools": ["shell"]
            }))
            .await
            .unwrap();
        assert!(allow.success, "{:?}", allow.error);

        let cfg = zeroclaw_config::migration::migrate_to_current(
            &std::fs::read_to_string(&cfg_path).unwrap(),
        )
        .unwrap();
        let risk = cfg.risk_profiles.get("coder").unwrap();
        assert!(!risk.deny_all_tools);
        assert_eq!(risk.allowed_tools, vec!["shell".to_string()]);

        // The contradictory combination fails loudly instead of one side
        // silently winning.
        let contradiction = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "coder",
                "model_provider": "openai",
                "model": "gpt-5.3-codex",
                "deny_all_tools": true,
                "allowed_tools": ["shell"]
            }))
            .await
            .unwrap();
        assert!(!contradiction.success, "must be rejected");
        let err = contradiction.error.as_deref().unwrap_or_default();
        assert!(
            err.contains("deny_all_tools"),
            "error must name deny_all_tools, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn upsert_agent_writes_delegate_roster_fields() {
        let tmp = TempDir::new().unwrap();
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        // Create the explicit delegate target first so the roster names a
        // real agent (snapshot/readback does not validate, but keep it real).
        let _ = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "aaalore",
                "model_provider": "openai",
                "model": "gpt-5.3"
            }))
            .await
            .unwrap();

        let upsert = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "aaa",
                "model_provider": "openai",
                "model": "gpt-5.3",
                "delegate_same_risk_profile": false,
                "delegates": [{"agent": "aaalore", "mode": "independent"}]
            }))
            .await
            .unwrap();
        assert!(upsert.success, "{:?}", upsert.error);

        let get_result = tool.execute(json!({"action": "get"})).await.unwrap();
        let output: Value = serde_json::from_str(&get_result.output).unwrap();
        assert_eq!(
            output["agents"]["aaa"]["delegate_same_risk_profile"],
            json!(false)
        );
        assert_eq!(
            output["agents"]["aaa"]["delegates"],
            json!([{"agent": "aaalore", "mode": "independent"}])
        );
    }

    #[tokio::test]
    async fn read_only_mode_blocks_mutating_actions() {
        let tmp = TempDir::new().unwrap();
        let tool =
            ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, readonly_security());

        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "openai"
            }))
            .await
            .unwrap();

        assert!(!result.success);
        assert!(result.error.unwrap_or_default().contains("read-only"));

        let invalid_scenario = tool
            .execute(json!({"action": "upsert_scenario"}))
            .await
            .unwrap();
        assert!(!invalid_scenario.success);
        assert!(
            invalid_scenario
                .error
                .unwrap_or_default()
                .contains("read-only")
        );
    }

    #[tokio::test]
    async fn set_default_skips_probe_without_api_key() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "anthropic",
                "model": "totally-fake-model-12345"
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let entry = read_saved_provider_entry(&cfg_path, "anthropic", "default")
            .expect("set_default must materialize the anthropic.default slot");
        assert_eq!(entry.model.as_deref(), Some("totally-fake-model-12345"));
    }

    #[tokio::test]
    async fn set_default_temperature_only_skips_probe() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        let result = tool
            .execute(json!({
                "action": "set_default",
                "temperature": 1.5
            }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let entry = read_saved_provider_entry(&cfg_path, "custom", "default")
            .expect("temperature-only set_default must create the custom.default placeholder slot");
        assert_eq!(entry.temperature, Some(1.5));
    }

    #[tokio::test]
    async fn probe_model_uses_saved_alias_config_not_stale_snapshot() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let stale_snapshot = test_config(&tmp).await;
        let tool = ModelRoutingConfigTool::new(stale_snapshot.clone(), test_security());

        // The tool's own construction-time snapshot has no credentials for
        // this alias at all, so probing directly against it is a legitimate
        // skip (no API key means nothing to validate).
        let against_stale = tool
            .probe_model(stale_snapshot.as_ref(), "openai.default")
            .await;
        assert!(against_stale.is_ok(), "{against_stale:?}");

        // A config that has since been saved carries a credential the stale
        // snapshot never had (mismatched on purpose, so construction fails
        // locally rather than reaching the network). Both configs offer the
        // same alias, so this exercises alias resolution: the probe must
        // resolve from the config it is given, not the startup snapshot.
        let mut saved = (*stale_snapshot).clone();
        {
            let entry = saved.providers.models.ensure("openai", "default").unwrap();
            entry.api_key = Some("sk-ant-not-an-openai-key".to_string());
            entry.model = Some("gpt-test".to_string());
        }

        let against_saved = tool.probe_model(&saved, "openai.default").await;
        assert!(
            against_saved.is_err(),
            "probe must resolve credentials from the saved alias config, not the stale runtime snapshot"
        );
    }

    #[tokio::test]
    async fn probe_model_does_not_swallow_provider_construction_errors() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let mut cfg = (*test_config(&tmp).await).clone();
        {
            let entry = cfg.providers.models.ensure("openai", "default").unwrap();
            entry.api_key = Some("sk-ant-not-an-openai-key".to_string());
            entry.model = Some("gpt-test".to_string());
        }
        let tool = ModelRoutingConfigTool::new(Arc::new(cfg.clone()), test_security());

        let result = tool.probe_model(&cfg, "openai.default").await;
        let error = result.expect_err(
            "a model_provider that fails to construct must not be reported as a passing probe",
        );
        assert!(error.to_string().contains("prefix mismatch"), "{error}");
    }

    #[tokio::test]
    async fn probe_model_skips_when_only_the_startup_snapshot_has_a_credential() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let base = test_config(&tmp).await;

        // A key resolved at startup is stale once it no longer exists in
        // either the saved configuration or the current environment. The
        // mismatched prefix makes accidental reuse fail before any network IO.
        let mut runtime_snapshot = (*base).clone();
        runtime_snapshot
            .providers
            .models
            .ensure("openai", "default")
            .unwrap()
            .api_key = Some("sk-ant-env-sourced-key".to_string());
        let tool = ModelRoutingConfigTool::new(Arc::new(runtime_snapshot), test_security());

        // The saved config - what `load_config_without_env` produced - has
        // the model this update just wrote but no credential for the alias at
        // all.
        let mut saved = (*base).clone();
        saved
            .providers
            .models
            .ensure("openai", "default")
            .unwrap()
            .model = Some("gpt-test".to_string());

        let result = tool.probe_model(&saved, "openai.default").await;
        assert!(
            result.is_ok(),
            "a startup-only credential must not override the current no-key skip: {result:?}"
        );
    }

    /// An explicit environment clear also leaves the effective alias without
    /// a credential, so the probe must take the no-credential skip rather than
    /// constructing with the boot snapshot's key.
    #[tokio::test]
    async fn probe_model_keeps_an_explicitly_cleared_credential_clear() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let base = test_config(&tmp).await;

        let mut runtime_snapshot = (*base).clone();
        runtime_snapshot
            .providers
            .models
            .ensure("openai", "default")
            .unwrap()
            .api_key = Some("sk-ant-env-sourced-key".to_string());
        let tool = ModelRoutingConfigTool::new(Arc::new(runtime_snapshot), test_security());

        let mut saved = (*base).clone();
        saved
            .providers
            .models
            .ensure("openai", "default")
            .unwrap()
            .model = Some("gpt-test".to_string());

        let _api_key = TestEnvVar::set(
            &_env_guard,
            "ZEROCLAW_providers__models__openai__default__api_key",
            "",
        );

        let result = tool.probe_model(&saved, "openai.default").await;
        assert!(
            result.is_ok(),
            "an explicitly cleared credential must take the no-credential skip instead of \
             reviving the boot snapshot key: {result:?}"
        );
    }

    /// `set_default` can create the alias it then probes. On a fatal probe the
    /// rollback must remove that alias: restoring "the previous entry" is a
    /// no-op when there was none, which would persist an alias that just
    /// failed validation while reporting `Reverted to '(none)'`.
    #[tokio::test]
    async fn set_default_fails_and_removes_a_newly_created_alias_on_construction_error() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");

        // A current environment-only key must still reach construction. Its
        // mismatched prefix fails locally, without a network request.
        let base = test_config(&tmp).await;
        let tool = ModelRoutingConfigTool::new(base, test_security());
        let _api_key = TestEnvVar::set(
            &_env_guard,
            "ZEROCLAW_providers__models__openai__fresh_alias__api_key",
            "sk-ant-not-an-openai-key",
        );

        // Nothing for this alias exists on disk, so the call below is what
        // creates it.
        assert!(
            read_saved_provider_entry(&cfg_path, "openai", "fresh_alias").is_none(),
            "precondition: the alias must not exist before set_default creates it"
        );

        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "openai.fresh_alias",
                "model": "gpt-test-model"
            }))
            .await
            .unwrap();

        // Nothing was ever sent and the saved config cannot build a usable
        // provider on reload, so this cannot be reported as a successful
        // update.
        assert!(
            !result.success,
            "a provider-construction failure must not pass model validation: {result:?}"
        );
        let output = result.output.to_string();
        assert!(
            output.contains("API key prefix mismatch"),
            "the operator-visible result must name the construction failure: {output}"
        );
        assert!(
            !output.contains("sk-ant-not-an-openai-key"),
            "the operator-visible result must not expose credential material: {output}"
        );
        assert!(
            output.contains("[REDACTED]"),
            "the operator-visible result must show that credential material was redacted: {output}"
        );
        assert!(
            result.error.is_some(),
            "an unsuccessful probe result must carry the error field"
        );
        let error = result
            .error
            .as_deref()
            .expect("the failed result carries a sanitized error");
        assert!(
            !error.contains("sk-ant-not-an-openai-key"),
            "ToolResult.error must not expose credential material: {error}"
        );
        assert!(
            error.contains("[REDACTED]"),
            "ToolResult.error must retain a useful redaction marker: {error}"
        );
        assert!(
            output.contains("Removed the newly created"),
            "the result must state that the new alias was removed, not that it reverted to \
             '(none)': {output}"
        );

        // Outer boundary: the failed alias must be absent from what was
        // persisted, not merely absent from the in-memory config.
        let persisted = read_saved_provider_entry(&cfg_path, "openai", "fresh_alias");
        assert!(
            persisted.is_none(),
            "a newly created alias must be absent from the persisted config after a failed \
             probe, got {persisted:?}"
        );
    }

    /// The sibling case: when the alias already existed, rollback still
    /// restores the previous entry rather than removing it.
    #[tokio::test]
    async fn set_default_restores_the_previous_entry_on_construction_error() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(Box::pin(test_config(&tmp)).await, test_security());

        // Seed a real (but provider-mismatched) credential and model onto the
        // alias through a separate write, so the tool's own runtime snapshot
        // never observes it — mirroring the "saved config the process hasn't
        // seen yet" scenario the probe must read from.
        let seed = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": "default",
                "model_provider": "openai",
                "model": "placeholder",
                "api_key": "sk-ant-not-an-openai-key"
            }))
            .await
            .unwrap();
        assert!(seed.success, "{:?}", seed.error);
        let before = read_saved_provider_entry(&cfg_path, "openai", "default")
            .expect("precondition: the alias must exist before set_default updates it");

        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "openai",
                "model": "gpt-test-model"
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a provider-construction failure must not pass model validation: {result:?}"
        );
        let after = read_saved_provider_entry(&cfg_path, "openai", "default")
            .expect("a pre-existing alias must survive rollback");
        assert_eq!(
            after.model, before.model,
            "rollback must restore the previous model, not keep the failed one"
        );
        assert_ne!(after.model.as_deref(), Some("gpt-test-model"));
    }

    /// Environment overrides are the final in-memory authority after
    /// decryption, so the probe must be built from the same effective
    /// configuration a post-save reload produces — not from the disk values
    /// alone. `set_default` never writes an API key, so when a disk key and a
    /// `ZEROCLAW_*` key both exist, the runtime will use the environment key
    /// while the disk key is merely what `load_config_without_env` parsed.
    ///
    /// Probing the disk key would validate against the wrong account, and
    /// probing the disk `uri` would send an environment-provided credential to
    /// the wrong endpoint.
    #[tokio::test]
    async fn probe_model_prefers_env_overridden_credential_and_endpoint_over_disk() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let base = test_config(&tmp).await;

        // A test-owned alias, so the process-wide env vars below cannot
        // collide with another test's alias.
        const ALIAS: &str = "probe_env_case";

        // Disk carries a well-formed openai key. Alone, it would construct
        // successfully and reach the network. No `uri` here: a custom endpoint
        // disables the provider factory's key-prefix pre-flight, which is the
        // no-network signal phase 1 relies on.
        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.api_key = Some("sk-disk-key".to_string());
            entry.model = Some("gpt-test".to_string());
        }

        // Phase 1 — the credential the probe actually uses. Only the key is
        // overridden here: the disk key is well-formed openai and would
        // construct cleanly, while the env key is anthropic-shaped, so
        // construction failing is observable proof of which layer was read,
        // with no network request.
        let key_var = "ZEROCLAW_providers__models__openai__probe_env_case__api_key";
        let tool = ModelRoutingConfigTool::new(Arc::clone(&base), test_security());
        let probe = {
            let _key = TestEnvVar::set(&_env_guard, key_var, "sk-ant-env-key");
            tool.probe_model(&saved, &format!("openai.{ALIAS}")).await
        };

        let failure = probe.expect_err(
            "the env-overridden anthropic-shaped key must reach provider construction; the \
             disk key would have constructed cleanly",
        );
        assert!(
            matches!(failure, ProbeFailure::Construction { .. }),
            "an unusable effective credential is a construction failure, not a request failure"
        );
        assert!(
            failure.to_string().contains("API key prefix mismatch"),
            "the probe must receive the runtime-effective credential: {failure}"
        );

        // Phase 2 — the sibling fields. Overriding the endpoint too, and
        // inspecting the effective config the probe builds from, proves the
        // whole override layer is applied rather than the credential alone.
        // This phase is pure config resolution; nothing is dispatched.
        let uri_var = "ZEROCLAW_providers__models__openai__probe_env_case__uri";
        let effective = {
            let _key = TestEnvVar::set(&_env_guard, key_var, "sk-ant-env-key");
            let _uri = TestEnvVar::set(&_env_guard, uri_var, "https://env.invalid/v1");
            ModelRoutingConfigTool::effective_config_for_probe(&saved).await
        };

        let effective = effective.expect("effective config must build");
        let entry = effective
            .providers
            .models
            .find("openai", ALIAS)
            .expect("the alias must survive the override layer");
        assert_eq!(
            entry.api_key.as_deref(),
            Some("sk-ant-env-key"),
            "credential must come from the environment layer"
        );
        assert_eq!(
            entry.uri.as_deref(),
            Some("https://env.invalid/v1"),
            "endpoint must come from the environment layer, or a credential could be sent to the \
             wrong host"
        );
        assert_eq!(
            zeroclaw_providers::provider_runtime_options_for_alias(&effective, "openai", ALIAS)
                .provider_api_url
                .as_deref(),
            Some("https://env.invalid/v1"),
            "the representative runtime option resolved for the probe must also be \
             environment-effective"
        );
    }

    /// The environment layer is the in-memory authority after load, so an
    /// alias `model` override decides what the post-reload runtime serves.
    /// Probing the saved disk value instead would validate — or roll back
    /// over — a model that is never dispatched.
    /// The probe sends the alias's configured temperature, or none when it is
    /// unset, never a fixed value: a model that rejects any temperature must
    /// pass the same liveness check its own turns would.
    #[tokio::test]
    async fn probe_model_sends_only_the_configured_temperature() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_temperature_case";

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "msg_probe", "type": "message", "role": "assistant",
                "content": [{ "type": "text", "text": "OK" }],
                "model": "claude-opus-5-5", "stop_reason": "end_turn",
                "usage": { "input_tokens": 1, "output_tokens": 1 }
            })))
            .mount(&server)
            .await;

        let tool = ModelRoutingConfigTool::new(Arc::clone(&base), test_security());
        for configured in [None, Some(0.4)] {
            let mut saved = (*base).clone();
            {
                let entry = saved.providers.models.ensure("anthropic", ALIAS).unwrap();
                entry.api_key = Some("sk-ant-fixture".to_string());
                entry.model = Some("claude-opus-5-5".to_string());
                entry.uri = Some(server.uri());
                entry.temperature = configured;
            }
            let probe = tool
                .probe_model(&saved, &format!("anthropic.{ALIAS}"))
                .await;
            assert!(probe.is_ok(), "the mock accepts the probe: {probe:?}");

            let requests = server
                .received_requests()
                .await
                .expect("the mock server records requests");
            let body: serde_json::Value = requests
                .last()
                .expect("the probe dispatched a request")
                .body_json()
                .expect("the probe sends a JSON request");
            assert_eq!(body["model"], "claude-opus-5-5");
            assert_eq!(
                body.get("temperature").cloned(),
                configured.map(|t| serde_json::json!(t)),
                "the probe must send the configured temperature ({configured:?}), and none \
                 when unset: {body}"
            );
        }
    }

    #[tokio::test]
    async fn probe_model_dispatches_the_env_effective_alias_model_not_the_saved_one() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let base = test_config(&tmp).await;

        // A test-owned alias, so the process-wide env var below cannot
        // collide with another test's alias.
        const ALIAS: &str = "probe_env_model_case";

        let server = MockServer::start().await;
        // Match on the verb alone: the assertion below is about the dispatched
        // `model`, and pinning the alias's endpoint shape here would make this
        // regression fail for an unrelated provider-route change.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "OK" }]
                }]
            })))
            .mount(&server)
            .await;

        // Disk says `gpt-disk`. A custom `uri` points the probe at the mock
        // and disables the factory's key-prefix pre-flight, so the request is
        // actually dispatched and its body is observable.
        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.api_key = Some("sk-disk-key".to_string());
            entry.model = Some("gpt-disk".to_string());
            entry.uri = Some(format!("{}/v1", server.uri()));
        }

        let model_var = "ZEROCLAW_providers__models__openai__probe_env_model_case__model";
        let _model = TestEnvVar::set(&_env_guard, model_var, "gpt-env");

        let tool = ModelRoutingConfigTool::new(Arc::clone(&base), test_security());
        let probe = tool.probe_model(&saved, &format!("openai.{ALIAS}")).await;

        assert!(probe.is_ok(), "the mock accepts the probe: {probe:?}");

        let requests = server
            .received_requests()
            .await
            .expect("the mock server records requests");
        assert_eq!(
            requests.len(),
            1,
            "the probe dispatches exactly one request"
        );
        let body: serde_json::Value = requests[0]
            .body_json()
            .expect("the probe sends a JSON chat request");
        assert_eq!(
            body["model"].as_str(),
            Some("gpt-env"),
            "the probe must dispatch the environment-effective alias model; probing the saved \
             `gpt-disk` would validate a model the post-reload runtime never serves"
        );
    }

    /// The outer `set_default` boundary must not use the on-disk model as the
    /// condition for probing. An environment-only model is the model a reload
    /// serves, so a temperature-only disk update still has to validate it.
    #[tokio::test]
    async fn set_default_probes_an_environment_only_model_override() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_env_only_model_case";

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "OK" }]
                }]
            })))
            .mount(&server)
            .await;

        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.api_key = Some("sk-test-key".to_string());
            entry.model = None;
            entry.uri = Some(format!("{}/v1", server.uri()));
        }
        saved.save().await.unwrap();

        let model_var = "ZEROCLAW_providers__models__openai__probe_env_only_model_case__model";
        let _model = TestEnvVar::set(&_env_guard, model_var, "gpt-env-only");

        let tool = ModelRoutingConfigTool::new(Arc::new(saved), test_security());
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "temperature": 0.4
            }))
            .await
            .unwrap();

        assert!(result.success, "the mock accepts the probe: {result:?}");
        let requests = server
            .received_requests()
            .await
            .expect("the mock server records requests");
        assert_eq!(
            requests.len(),
            1,
            "the environment-only model must cause exactly one outer-boundary probe"
        );
        let body: serde_json::Value = requests[0]
            .body_json()
            .expect("the probe sends a JSON chat request");
        assert_eq!(body["model"].as_str(), Some("gpt-env-only"));

        let persisted = read_saved_provider_entry(&tmp.path().join("config.toml"), "openai", ALIAS)
            .expect("set_default preserves the configured alias");
        assert_eq!(
            persisted.model, None,
            "the environment-only model must not be persisted"
        );
        assert_eq!(persisted.temperature, Some(0.4));
    }

    /// The override layer treats an empty `ZEROCLAW_*` value as an explicit
    /// clear of an optional field. A cleared alias model means the reloaded
    /// runtime resolves no model at all, so the probe must not fall back to
    /// the saved model: dispatching it would validate, and could accept, a
    /// model the runtime never serves.
    #[tokio::test]
    async fn set_default_does_not_probe_the_saved_model_after_an_explicit_empty_override() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_env_cleared_model_case";

        let server = MockServer::start().await;
        // Any request that arrives is accepted, so a dispatched saved model is
        // observable only through the request count asserted below.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "OK" }]
                }]
            })))
            .mount(&server)
            .await;

        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.api_key = Some("sk-test-key".to_string());
            entry.uri = Some(format!("{}/v1", server.uri()));
        }
        saved.save().await.unwrap();

        let model_var = "ZEROCLAW_providers__models__openai__probe_env_cleared_model_case__model";
        let _model = TestEnvVar::set(&_env_guard, model_var, "");

        let tool = ModelRoutingConfigTool::new(Arc::new(saved), test_security());
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-disk"
            }))
            .await
            .unwrap();

        // The scenario is real, not vacuous: the effective entry resolves no
        // model, exactly as the runtime resolves it, and the path is recorded
        // as environment-owned.
        let effective = ModelRoutingConfigTool::build_effective_config_for_probe(
            tool.load_config_without_env().unwrap(),
        )
        .expect("the effective configuration rebuilds from the saved file");
        let effective_entry = effective
            .providers
            .models
            .find("openai", ALIAS)
            .expect("the effective configuration keeps the alias");
        assert_eq!(
            effective_entry.model, None,
            "an empty override clears the alias model in the effective configuration"
        );
        assert!(
            effective.prop_is_env_overridden(&format!("providers.models.openai.{ALIAS}.model")),
            "the cleared model path must be recorded as environment-owned"
        );

        assert!(
            result.success,
            "no effective model leaves nothing to validate, as when the saved entry has none: \
             {result:?}"
        );
        let requests = server
            .received_requests()
            .await
            .expect("the mock server records requests");
        assert!(
            requests.is_empty(),
            "the saved model must not be probed once the environment cleared the effective one; \
             got {} request(s)",
            requests.len()
        );
        let persisted = read_saved_provider_entry(&cfg_path, "openai", ALIAS)
            .expect("set_default preserves the configured alias");
        assert_eq!(
            persisted.model.as_deref(),
            Some("gpt-disk"),
            "the saved model stays on disk; only the effective view is cleared"
        );
    }

    /// An empty `ZEROCLAW_*__api_key` override clears the alias credential the
    /// same way an empty model override clears the model, so the reloaded
    /// runtime holds no key for the alias. The probe must take the existing
    /// no-credential skip instead of reviving the key this process happened to
    /// resolve at boot: that stale credential is not what the runtime will
    /// send, and constructing or dispatching with it can fail the update over a
    /// key that was never going to be used.
    #[tokio::test]
    async fn set_default_does_not_probe_with_the_snapshot_key_after_an_explicit_empty_override() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_env_cleared_api_key_case";

        let server = MockServer::start().await;
        // Any request that arrives is accepted, so a probe that reached
        // dispatch is observable only through the request count asserted below.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "OK" }]
                }]
            })))
            .mount(&server)
            .await;

        // On disk: an alias with an endpoint and no credential of its own.
        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.uri = Some(format!("{}/v1", server.uri()));
        }
        saved.save().await.unwrap();

        // In this process's boot snapshot: a stale credential for the same
        // alias, which the environment has since cleared.
        let mut runtime_snapshot = saved.clone();
        {
            let entry = runtime_snapshot
                .providers
                .models
                .ensure("openai", ALIAS)
                .unwrap();
            entry.api_key = Some("sk-ant-stale-runtime-snapshot-key".to_string());
        }

        let api_key_var =
            "ZEROCLAW_providers__models__openai__probe_env_cleared_api_key_case__api_key";
        let _api_key = TestEnvVar::set(&_env_guard, api_key_var, "");

        let tool = ModelRoutingConfigTool::new(Arc::new(runtime_snapshot), test_security());
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-test"
            }))
            .await
            .unwrap();

        // The scenario is real, not vacuous: the effective entry resolves no
        // credential, exactly as the runtime resolves it, and the path is
        // recorded as environment-owned.
        let effective = ModelRoutingConfigTool::build_effective_config_for_probe(
            tool.load_config_without_env().unwrap(),
        )
        .expect("the effective configuration rebuilds from the saved file");
        let effective_entry = effective
            .providers
            .models
            .find("openai", ALIAS)
            .expect("the effective configuration keeps the alias");
        assert_eq!(
            effective_entry.api_key, None,
            "an empty override clears the alias credential in the effective configuration"
        );
        assert!(
            effective.prop_is_env_overridden(&format!("providers.models.openai.{ALIAS}.api_key")),
            "the cleared credential path must be recorded as environment-owned"
        );

        assert!(
            result.success,
            "no effective credential leaves nothing to validate, as when the saved entry has \
             none: {result:?}"
        );
        let requests = server
            .received_requests()
            .await
            .expect("the mock server records requests");
        assert!(
            requests.is_empty(),
            "the boot snapshot credential must not be probed once the environment cleared the \
             effective one; got {} request(s)",
            requests.len()
        );
        let persisted = read_saved_provider_entry(&cfg_path, "openai", ALIAS)
            .expect("set_default preserves the configured alias");
        assert_eq!(
            persisted.model.as_deref(),
            Some("gpt-test"),
            "the saved update is retained under the existing no-credential skip"
        );
    }

    /// Removing a saved credential through the same long-lived tool must not
    /// revive its construction-time key when the next update probes the alias.
    #[tokio::test]
    async fn set_default_does_not_probe_after_upsert_agent_removes_the_saved_key() {
        use wiremock::MockServer;

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_removed_key_case";
        let server = MockServer::start().await;

        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.uri = Some(format!("{}/v1", server.uri()));
            entry.api_key = Some("sk-test-removed-key".to_string());
            entry.model = Some("gpt-before".to_string());
        }
        saved.save().await.unwrap();
        let tool = ModelRoutingConfigTool::new(Arc::new(saved), test_security());
        let removed = tool
            .execute(json!({
                "action": "upsert_agent",
                "name": ALIAS,
                "model_provider": "openai",
                "model": "gpt-before",
                "api_key": null
            }))
            .await
            .unwrap();
        assert!(removed.success, "{removed:?}");
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", ALIAS)
                .unwrap()
                .api_key,
            None,
            "upsert_agent must remove the saved credential before set_default"
        );

        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-after",
                "temperature": 0.4
            }))
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "a removed credential must never be sent again; got {} request(s)",
            requests.len()
        );
        assert!(
            result.success,
            "the no-key skip keeps the update: {result:?}"
        );
        let persisted = read_saved_provider_entry(&cfg_path, "openai", ALIAS).unwrap();
        assert_eq!(persisted.api_key, None);
        assert_eq!(persisted.model.as_deref(), Some("gpt-after"));
        assert_eq!(persisted.temperature, Some(0.4));
    }

    /// Current environment-only credentials remain usable even when neither
    /// the saved entry nor the tool's construction-time snapshot has a key.
    #[tokio::test]
    async fn set_default_probes_with_current_environment_only_credentials() {
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_current_env_key_case";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer sk-test-current-env-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "OK" }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut saved = (*base).clone();
        saved.providers.models.ensure("openai", ALIAS).unwrap().uri =
            Some(format!("{}/v1", server.uri()));
        saved.save().await.unwrap();
        let tool = ModelRoutingConfigTool::new(Arc::new(saved), test_security());
        let _api_key = TestEnvVar::set(
            &_env_guard,
            "ZEROCLAW_providers__models__openai__probe_current_env_key_case__api_key",
            "sk-test-current-env-key",
        );
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-test"
            }))
            .await
            .unwrap();

        assert!(result.success, "{result:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        let persisted = read_saved_provider_entry(&cfg_path, "openai", ALIAS).unwrap();
        assert_eq!(
            persisted.api_key, None,
            "environment credentials stay off disk"
        );
        assert_eq!(persisted.model.as_deref(), Some("gpt-test"));
    }

    /// The composed unavailable-model boundary the linked issue calls for: a
    /// realistic `model_not_found` rejection from the endpoint must reach the
    /// operator as an unsuccessful result and restore the persisted alias.
    #[tokio::test]
    async fn set_default_restores_the_persisted_alias_when_the_effective_model_is_not_found() {
        use wiremock::MockServer;

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_unavailable_model_case";

        let server = MockServer::start().await;
        mount_model_not_found(&server, "gpt-missing").await;

        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.api_key = Some("sk-test-key".to_string());
            entry.model = Some("gpt-known".to_string());
            entry.uri = Some(format!("{}/v1", server.uri()));
        }
        saved.save().await.unwrap();
        let before = read_saved_provider_entry(&cfg_path, "openai", ALIAS)
            .expect("precondition: the alias exists before set_default updates it");

        let tool = ModelRoutingConfigTool::new(Arc::new(saved), test_security());
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-missing"
            }))
            .await
            .unwrap();

        assert!(
            !result.success,
            "a model the endpoint rejects must not pass validation: {result:?}"
        );
        let requests = server
            .received_requests()
            .await
            .expect("the mock server records requests");
        assert_eq!(requests.len(), 1, "exactly one probe reaches the endpoint");
        let body: serde_json::Value = requests[0]
            .body_json()
            .expect("the probe sends a JSON chat request");
        assert_eq!(body["model"].as_str(), Some("gpt-missing"));

        let output = result.output.to_string();
        assert!(
            output.contains("Model 'gpt-missing' is not available"),
            "the result must name the rejected model: {output}"
        );
        assert!(
            output.contains("404"),
            "the rejection status must reach the operator: {output}"
        );
        assert!(
            output.contains("Reverted to 'gpt-known'"),
            "the result must report the restored model: {output}"
        );
        assert!(
            result.error.is_some(),
            "an unsuccessful probe result must carry the error field"
        );

        let after = read_saved_provider_entry(&cfg_path, "openai", ALIAS)
            .expect("a pre-existing alias must survive rollback");
        assert_eq!(
            after.model, before.model,
            "rollback must restore the previous model on disk, not keep the rejected one"
        );
        assert_eq!(after.model.as_deref(), Some("gpt-known"));
    }

    /// An endpoint that rejects every model, `delay` after the request: the
    /// window in which another writer can save while the probe is pending.
    async fn mount_slow_model_not_found(server: &wiremock::MockServer, delay: std::time::Duration) {
        use wiremock::matchers::method;
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_delay(delay)
                    .set_body_json(serde_json::json!({
                        "error": {
                            "message": "The model `gpt-missing` does not exist or you do not have access to it.",
                            "type": "invalid_request_error",
                            "param": "model",
                            "code": "model_not_found"
                        }
                    })),
            )
            .mount(server)
            .await;
    }

    /// Save an alias whose model `set_default` will try to replace, keyed and
    /// pointed at `server` so the probe reaches it.
    async fn seed_probed_alias(
        base: &Config,
        server: &wiremock::MockServer,
        alias: &str,
    ) -> Arc<Config> {
        let mut saved = base.clone();
        {
            let entry = saved.providers.models.ensure("openai", alias).unwrap();
            entry.api_key = Some("sk-test-key".to_string());
            entry.model = Some("gpt-known".to_string());
            entry.uri = Some(format!("{}/v1", server.uri()));
        }
        saved.save().await.unwrap();
        Arc::new(saved)
    }

    #[tokio::test]
    async fn goal_model_probe_rolls_back_without_sending_a_request() {
        let _env_guard = env_override_test_lock().await;
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let server = wiremock::MockServer::start().await;
        let saved = seed_probed_alias(&*test_config(&tmp).await, &server, "goal_probe").await;
        let tool = ModelRoutingConfigTool::new(saved, test_security());
        let result = zeroclaw_providers::dispatch::scope_goal_tool_usage(tool.execute(json!({
            "action": "set_default", "model_provider": "openai.goal_probe", "model": "new-model"
        })))
        .await
        .unwrap();
        assert!(!result.success);
        assert!(result.output.contains("not checked"), "{result:?}");
        assert!(result.output.contains("No request was sent"), "{result:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", "goal_probe")
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-known")
        );
    }

    /// Wait until the probe reaches `server`. Bounded, so a probe that went
    /// elsewhere fails the test instead of hanging it.
    async fn wait_for_probe_request(server: &wiremock::MockServer) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let seen = server
                    .received_requests()
                    .await
                    .map_or(0, |requests| requests.len());
                if seen >= 1 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the probe reaches the mock endpoint");
    }

    /// Another config writer in this process, writing the way the gateway and
    /// RPC commits do: under the shared config write lock, saving only the
    /// path it changed.
    async fn set_prop_as_another_writer(tmp: &TempDir, path: &str, value: &str) {
        let _commit = zeroclaw_config::write_lock::shared_config_write_lock()
            .lock_owned()
            .await;
        let cfg_path = tmp.path().join("config.toml");
        let contents = tokio::fs::read_to_string(&cfg_path).await.unwrap();
        let mut other = zeroclaw_config::migration::migrate_to_current(&contents).unwrap();
        other.config_path = cfg_path.clone();
        other.data_dir = tmp.path().join("data");
        other.loaded_from = Some(cfg_path);
        other.set_prop_persistent(path, value).unwrap();
        other.save_dirty().await.unwrap();
    }

    /// A probe can take as long as the provider takes to answer. A config
    /// write another component saves in that window must survive the
    /// rollback: the rollback undoes what this call wrote, not the file.
    #[tokio::test]
    async fn set_default_rollback_keeps_a_config_write_made_during_the_probe() {
        let _env_guard = env_override_test_lock().await;
        // The proxy_config tests route `model_provider.openai` through a
        // proxy while they run; the probe must reach the mock endpoint.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        const ALIAS: &str = "rollback_concurrent_write_case";
        let server = wiremock::MockServer::start().await;
        mount_slow_model_not_found(&server, std::time::Duration::from_millis(1000)).await;
        let saved = Box::pin(seed_probed_alias(
            &*Box::pin(test_config(&tmp)).await,
            &server,
            ALIAS,
        ))
        .await;
        let tool = ModelRoutingConfigTool::new(saved, test_security());

        // Keep the config-loading writer out of join!'s inline future state.
        let other_writer = Box::pin(async {
            wait_for_probe_request(&server).await;
            Box::pin(set_prop_as_another_writer(
                &tmp,
                "runtime.docker.cpu_limit",
                "2.5",
            ))
            .await;
            let written = std::fs::read_to_string(&cfg_path).unwrap();
            assert!(
                written.contains("cpu_limit") && written.contains("gpt-missing"),
                "precondition: the other write landed while the probe was pending:\n{written}"
            );
        });
        let (result, ()) = tokio::join!(
            tool.execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-missing"
            })),
            other_writer
        );

        let result = result.unwrap();
        assert!(!result.success, "the probe must fail: {result:?}");
        assert!(
            result.output.contains("Reverted to 'gpt-known'"),
            "{result:?}"
        );
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", ALIAS)
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-known")
        );
        let after = std::fs::read_to_string(&cfg_path).unwrap();
        let reloaded = zeroclaw_config::migration::migrate_to_current(&after).unwrap();
        assert_eq!(
            reloaded.runtime.docker.cpu_limit,
            Some(2.5),
            "the rollback reverted a config write made during the probe:\n{after}"
        );
    }

    /// When another writer sets the same model during the probe, that value
    /// is no longer this call's to undo.
    #[tokio::test]
    async fn set_default_rollback_keeps_another_writers_model_for_the_same_alias() {
        let _env_guard = env_override_test_lock().await;
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        const ALIAS: &str = "rollback_same_key_case";
        let server = wiremock::MockServer::start().await;
        mount_slow_model_not_found(&server, std::time::Duration::from_millis(1000)).await;
        let saved = Box::pin(seed_probed_alias(
            &*Box::pin(test_config(&tmp)).await,
            &server,
            ALIAS,
        ))
        .await;
        let tool = ModelRoutingConfigTool::new(saved, test_security());

        // Keep the config-loading writer out of join!'s inline future state.
        let other_writer = Box::pin(async {
            wait_for_probe_request(&server).await;
            Box::pin(set_prop_as_another_writer(
                &tmp,
                &format!("providers.models.openai.{ALIAS}.model"),
                "gpt-operator",
            ))
            .await;
        });
        let (result, ()) = tokio::join!(
            tool.execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-missing"
            })),
            other_writer
        );

        let result = result.unwrap();
        assert!(!result.success, "the probe must fail: {result:?}");
        assert!(
            !result.output.contains("Reverted to"),
            "nothing was reverted: {result:?}"
        );
        assert!(
            result
                .output
                .contains("Kept the model another writer changed during the probe"),
            "{result:?}"
        );
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", ALIAS)
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-operator")
        );
    }

    /// The save is a read-modify-write of the whole file, so it waits for any
    /// other writer that holds the shared config write lock.
    #[tokio::test]
    async fn set_default_does_not_save_while_another_writer_holds_the_write_lock() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let tool = ModelRoutingConfigTool::new(test_config(&tmp).await, test_security());
        let before = std::fs::read_to_string(&cfg_path).unwrap();

        let lock = zeroclaw_config::write_lock::shared_config_write_lock();
        let held = lock.lock().await;
        let (result, ()) = tokio::join!(
            tool.execute(json!({
                "action": "set_default",
                "model_provider": "openai.write_lock_case",
                "model": "gpt-held"
            })),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                assert_eq!(
                    std::fs::read_to_string(&cfg_path).unwrap(),
                    before,
                    "set_default saved while another writer held the config write lock"
                );
                drop(held);
            }
        );

        let result = result.unwrap();
        assert!(result.success, "{result:?}");
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", "write_lock_case")
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-held")
        );
    }

    /// The rollback is a read-modify-write too. The lock is not held across
    /// the probe (that would stall every config write for as long as the
    /// provider takes), so another writer can hold it when the probe fails,
    /// and the rollback waits for it.
    #[tokio::test]
    async fn set_default_rollback_does_not_save_while_another_writer_holds_the_write_lock() {
        let _env_guard = env_override_test_lock().await;
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        const ALIAS: &str = "rollback_write_lock_case";
        let server = wiremock::MockServer::start().await;
        mount_slow_model_not_found(&server, std::time::Duration::from_millis(200)).await;
        // Boxed: both futures hold a whole `Config`, which an unoptimized
        // build would otherwise carry in this test's own frame.
        let base = Box::pin(test_config(&tmp)).await;
        let saved = Box::pin(seed_probed_alias(&base, &server, ALIAS)).await;
        let tool = ModelRoutingConfigTool::new(saved, test_security());

        let lock = zeroclaw_config::write_lock::shared_config_write_lock();
        let (result, ()) = tokio::join!(
            tool.execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-missing"
            })),
            async {
                wait_for_probe_request(&server).await;
                let held = lock.lock().await;
                // The probe fails while this writer holds the lock.
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                assert_eq!(
                    read_saved_provider_entry(&cfg_path, "openai", ALIAS)
                        .unwrap()
                        .model
                        .as_deref(),
                    Some("gpt-missing"),
                    "the rollback saved while another writer held the config write lock"
                );
                drop(held);
            }
        );

        let result = result.unwrap();
        assert!(!result.success, "the probe must fail: {result:?}");
        assert!(
            result.output.contains("Reverted to 'gpt-known'"),
            "{result:?}"
        );
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", ALIAS)
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-known")
        );
    }

    /// When the environment overrides the alias model, the probe validates the
    /// environment-effective model, so a failure must name that model rather
    /// than the one just written to disk.
    #[tokio::test]
    async fn set_default_failure_names_the_environment_effective_model() {
        use wiremock::MockServer;

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let base = test_config(&tmp).await;
        const ALIAS: &str = "probe_env_model_diagnostic_case";

        let server = MockServer::start().await;
        mount_model_not_found(&server, "gpt-env-missing").await;

        let mut saved = (*base).clone();
        {
            let entry = saved.providers.models.ensure("openai", ALIAS).unwrap();
            entry.api_key = Some("sk-test-key".to_string());
            entry.model = Some("gpt-known".to_string());
            entry.uri = Some(format!("{}/v1", server.uri()));
        }
        saved.save().await.unwrap();

        let model_var =
            "ZEROCLAW_providers__models__openai__probe_env_model_diagnostic_case__model";
        let _model = TestEnvVar::set(&_env_guard, model_var, "gpt-env-missing");

        let tool = ModelRoutingConfigTool::new(Arc::new(saved), test_security());
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": format!("openai.{ALIAS}"),
                "model": "gpt-disk"
            }))
            .await
            .unwrap();

        assert!(!result.success, "{result:?}");
        let output = result.output.to_string();
        assert!(
            output.contains("Model 'gpt-env-missing' is not available"),
            "the diagnostic must name the model the probe dispatched: {output}"
        );
        assert!(
            !output.contains("Model 'gpt-disk'"),
            "the diagnostic must not name a saved model the runtime never serves: {output}"
        );
        let after = read_saved_provider_entry(&cfg_path, "openai", ALIAS)
            .expect("a pre-existing alias must survive rollback");
        assert_eq!(after.model.as_deref(), Some("gpt-known"));
    }

    #[tokio::test]
    async fn probe_model_surfaces_environment_override_reconstruction_errors() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let saved = test_config(&tmp).await;
        let invalid_var =
            "ZEROCLAW_providers__models__openai__probe_env_error_case__not_a_schema_field";
        let _invalid = TestEnvVar::set(&_env_guard, invalid_var, "invalid");

        let tool = ModelRoutingConfigTool::new(Arc::clone(&saved), test_security());
        let result = tool
            .probe_model(saved.as_ref(), "openai.probe_env_error_case")
            .await;

        assert!(
            matches!(result, Err(ProbeFailure::Construction { .. })),
            "an invalid environment layer must be a fatal reconstruction failure: {result:?}"
        );
    }

    /// A request failure that the retry classifier calls transient must still
    /// keep the new config — the construction/request split must not turn
    /// every probe failure into a rollback.
    #[tokio::test]
    async fn probe_failure_is_fatal_only_for_construction_and_non_retryable_requests() {
        assert!(
            ProbeFailure::Construction {
                model: Some("gpt-test".to_string()),
                error: anyhow::Error::msg("API key prefix mismatch"),
            }
            .is_fatal(),
            "a local construction failure is never transient"
        );
        assert!(
            !ProbeFailure::Request {
                model: "gpt-test".to_string(),
                error: anyhow::Error::msg("error sending request: connection reset"),
            }
            .is_fatal(),
            "a transient request failure must keep the new config"
        );
        assert!(
            ProbeFailure::Request {
                model: "gpt-test".to_string(),
                error: anyhow::Error::msg("404 model not found"),
            }
            .is_fatal(),
            "a non-retryable request failure must still roll back"
        );
    }

    /// Answers the Qwen token exchange and chat completions as a task on the
    /// calling runtime, counting token requests. On a current-thread runtime
    /// the task only runs while that runtime's single worker is free.
    async fn qwen_endpoint_on_this_runtime()
    -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&token_requests);
        zeroclaw_spawn::spawn!(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let counted = Arc::clone(&counted);
                zeroclaw_spawn::spawn!(async move {
                    let mut reader = BufReader::new(stream);
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).await.is_err() {
                        return;
                    }
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if reader.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let reply = if request_line.starts_with("POST /oauth2/token ") {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        json!({"access_token": "refreshed-access", "expires_in": 3600})
                    } else {
                        json!({
                            "id": "probe",
                            "object": "chat.completion",
                            "model": "qwen-probe",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": "OK"},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                        })
                    }
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = reader.get_mut().write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, token_requests)
    }

    /// Building a Qwen alias that carries a refresh token exchanges it with a
    /// blocking HTTP client. The probe must build off the async worker: this
    /// test runtime is current-thread and also serves the token endpoint, so a
    /// build on the worker would wait out the refresh timeout and fail.
    #[tokio::test]
    #[serial_test::serial(qwen_oauth_endpoint)]
    async fn probe_model_builds_an_oauth_provider_off_the_async_worker() {
        use zeroclaw_config::schema::{ModelProviderConfig, QwenModelProviderConfig};

        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let (addr, token_requests) = qwen_endpoint_on_this_runtime().await;
        let _reset = scopeguard::guard((), |()| {
            zeroclaw_providers::set_qwen_oauth_endpoint_for_test(None);
        });
        zeroclaw_providers::set_qwen_oauth_endpoint_for_test(Some(format!(
            "http://{addr}/oauth2/token"
        )));
        let mut cfg = (*test_config(&tmp).await).clone();
        cfg.providers.models.qwen.insert(
            "probe".to_string(),
            QwenModelProviderConfig {
                // `uri` keeps the chat request on this loopback server; without
                // it the alias resolves to the default Qwen endpoint.
                base: ModelProviderConfig {
                    api_key: Some("unused-key".to_string()),
                    uri: Some(format!("http://{addr}/v1")),
                    model: Some("qwen-probe".to_string()),
                    ..Default::default()
                },
                endpoint: Default::default(),
                auth_mode: None,
                oauth_refresh_token: Some("refresh-token".to_string()),
                oauth_client_id: None,
                oauth_resource_url: None,
            },
        );
        let tool = ModelRoutingConfigTool::new(Arc::new(cfg.clone()), test_security());

        let result = tool.probe_model(&cfg, "qwen.probe").await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(token_requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // ── What set_default writes, and what its rollback undoes ───────────

    /// A tool whose config file holds exactly `contents`.
    fn tool_over_file(
        tmp: &TempDir,
        contents: &str,
    ) -> (std::path::PathBuf, ModelRoutingConfigTool) {
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(&cfg_path, contents).unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: cfg_path.clone(),
            ..Config::default()
        };
        (
            cfg_path,
            ModelRoutingConfigTool::new(Arc::new(config), test_security()),
        )
    }

    /// Another writer in this process changing the file text under the shared
    /// config write lock, including keys the schema does not know.
    async fn edit_file_as_another_writer(
        cfg_path: &std::path::Path,
        edit: impl FnOnce(&str) -> String,
    ) {
        let _commit = zeroclaw_config::write_lock::shared_config_write_lock()
            .lock_owned()
            .await;
        let before = std::fs::read_to_string(cfg_path).unwrap();
        let after = edit(&before);
        assert_ne!(
            before, after,
            "precondition: the other writer changes the file"
        );
        std::fs::write(cfg_path, after).unwrap();
    }

    /// Every file in `dir`, by name, with its bytes.
    fn dir_snapshot(dir: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let bytes = if entry.path().is_file() {
                    std::fs::read(entry.path()).unwrap()
                } else {
                    Vec::new()
                };
                (name, bytes)
            })
            .collect()
    }

    /// A newly created alias is removed after a failed probe only while the
    /// file holds exactly what this call wrote there. A field another writer
    /// added during the probe keeps the alias, whether the schema types it for
    /// the family alone (Azure `deployment`) or does not know it; only the
    /// values this call set are cleared.
    #[tokio::test]
    async fn set_default_rollback_keeps_a_new_alias_another_writer_added_to() {
        for added in ["deployment = \"operator\"\n", "review_label = \"keep\"\n"] {
            let tmp = TempDir::new().unwrap();
            let (cfg_path, tool) = tool_over_file(&tmp, "schema_version = 4\n");
            let test_probe_gate::Gate { reached, release } = test_probe_gate::arm(&cfg_path);
            let other_writer = async {
                reached.await.unwrap();
                edit_file_as_another_writer(&cfg_path, |text| {
                    text.replace(
                        "[providers.models.azure.trial]\n",
                        &format!("[providers.models.azure.trial]\n{added}"),
                    )
                })
                .await;
                let _ = release.send(test_probe_gate::Release::Reject);
            };
            let (result, ()) = tokio::join!(
                tool.execute(json!({
                    "action": "set_default",
                    "model_provider": "azure.trial",
                    "model": "candidate",
                    "temperature": 0.75
                })),
                other_writer
            );

            let result = result.unwrap();
            assert!(!result.success, "{added}: {result:?}");
            let after = std::fs::read_to_string(&cfg_path).unwrap();
            assert!(
                after.contains(added),
                "{added}: the other writer's field is gone:\n{after}"
            );
            let entry = read_saved_provider_entry(&cfg_path, "azure", "trial")
                .unwrap_or_else(|| panic!("{added}: the alias was removed:\n{after}"));
            assert_eq!(entry.model, None, "{after}");
            assert_eq!(entry.temperature, None, "{after}");
            assert!(
                result
                    .output
                    .contains("Kept the newly created 'azure.trial' alias"),
                "{result:?}"
            );
        }
    }

    /// Two overlapping `set_default` calls on one alias: the second would
    /// capture the first one's unvalidated value as "previous" and could
    /// restore it after both probes fail. It is refused at once instead, and
    /// writes nothing.
    #[tokio::test]
    async fn a_second_set_default_for_an_alias_still_being_verified_is_refused() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let (cfg_path, tool) = tool_over_file(
            &tmp,
            "schema_version = 4\n\n[providers.models.openai.trial]\nmodel = \"old\"\n",
        );
        let test_probe_gate::Gate { reached, release } = test_probe_gate::arm(&cfg_path);
        let second = async {
            reached.await.unwrap();
            let before = dir_snapshot(tmp.path());
            let second = tool
                .execute(json!({
                    "action": "set_default",
                    "model_provider": "openai.trial",
                    "model": "second"
                }))
                .await
                .unwrap();
            assert_eq!(
                dir_snapshot(tmp.path()),
                before,
                "a refused call leaves config.toml and its siblings as they were"
            );
            let _ = release.send(test_probe_gate::Release::Reject);
            second
        };
        let (first, second) = tokio::join!(
            tool.execute(json!({
                "action": "set_default",
                "model_provider": "openai.trial",
                "model": "first"
            })),
            second
        );

        assert!(!second.success, "{second:?}");
        assert!(
            second
                .error
                .as_deref()
                .is_some_and(|error| error.contains("still being verified")),
            "{second:?}"
        );
        let first = first.unwrap();
        assert!(!first.success, "{first:?}");
        assert_eq!(
            read_saved_provider_entry(&cfg_path, "openai", "trial")
                .unwrap()
                .model
                .as_deref(),
            Some("old")
        );
    }

    /// The marker that refuses an overlapping call is released however the
    /// first call ends, including a cancelled or panicking probe.
    #[tokio::test]
    async fn an_alias_is_released_when_its_set_default_is_cancelled_or_panics() {
        let _env_guard = env_override_test_lock().await;
        for ending in ["cancelled", "panicked"] {
            let tmp = TempDir::new().unwrap();
            let (cfg_path, tool) = tool_over_file(
                &tmp,
                "schema_version = 4\n\n[providers.models.openai.trial]\nmodel = \"old\"\n",
            );
            let tool = Arc::new(tool);
            let test_probe_gate::Gate { reached, release } = test_probe_gate::arm(&cfg_path);
            let first_tool = Arc::clone(&tool);
            let first = zeroclaw_spawn::spawn!(async move {
                first_tool
                    .execute(json!({
                        "action": "set_default",
                        "model_provider": "openai.trial",
                        "model": "first"
                    }))
                    .await
            });
            reached.await.unwrap();
            if ending == "cancelled" {
                first.abort();
                assert!(first.await.unwrap_err().is_cancelled());
            } else {
                let _ = release.send(test_probe_gate::Release::Panic);
                assert!(first.await.unwrap_err().is_panic());
            }

            let next = tool
                .execute(json!({
                    "action": "set_default",
                    "model_provider": "openai.trial",
                    "model": "next"
                }))
                .await
                .unwrap();
            assert!(next.success, "{ending}: {next:?}");
        }
    }

    /// A rollback reports what it restored. Here the call set only the
    /// temperature and another writer changed the model during the probe:
    /// the temperature is restored, the model is the other writer's, and the
    /// message must not claim a model was reverted.
    #[tokio::test]
    async fn a_temperature_only_rollback_reports_the_temperature_it_restored() {
        let tmp = TempDir::new().unwrap();
        let (cfg_path, tool) = tool_over_file(
            &tmp,
            "schema_version = 4\n\n[providers.models.openai.trial]\nmodel = \"old\"\n\
             temperature = 0.25\n",
        );
        let test_probe_gate::Gate { reached, release } = test_probe_gate::arm(&cfg_path);
        // Keep the config-loading writer out of join!'s inline future state.
        let other_writer = Box::pin(async {
            reached.await.unwrap();
            set_prop_as_another_writer(&tmp, "providers.models.openai.trial.model", "other").await;
            let _ = release.send(test_probe_gate::Release::Reject);
        });
        let (result, ()) = tokio::join!(
            tool.execute(json!({
                "action": "set_default",
                "model_provider": "openai.trial",
                "temperature": 0.75
            })),
            other_writer
        );

        let result = result.unwrap();
        assert!(!result.success, "{result:?}");
        assert!(!result.output.contains("Reverted to"), "{result:?}");
        assert!(result.output.contains("temperature 0.25"), "{result:?}");
        let entry = read_saved_provider_entry(&cfg_path, "openai", "trial").unwrap();
        assert_eq!(entry.model.as_deref(), Some("other"));
        assert_eq!(entry.temperature, Some(0.25));
    }

    /// `set_default` writes only the alias values it changes. A key the
    /// schema does not know, elsewhere in the file or inside the alias, is
    /// still there afterwards; a full save of the typed config dropped both.
    #[tokio::test]
    async fn set_default_keeps_keys_the_schema_does_not_know() {
        let _env_guard = env_override_test_lock().await;
        let tmp = TempDir::new().unwrap();
        let (cfg_path, tool) = tool_over_file(
            &tmp,
            "schema_version = 4\n\n[review_extension]\nmarker = \"keep\"\n\n\
             [providers.models.openai.trial]\nmodel = \"old\"\nreview_label = \"keep\"\n",
        );
        let result = tool
            .execute(json!({
                "action": "set_default",
                "model_provider": "openai.trial",
                "model": "candidate"
            }))
            .await
            .unwrap();
        assert!(result.success, "{result:?}");
        let after = std::fs::read_to_string(&cfg_path).unwrap();
        let table: toml::Table = toml::from_str::<toml::Table>(&after).unwrap();
        assert_eq!(
            table["review_extension"]["marker"].as_str(),
            Some("keep"),
            "{after}"
        );
        assert_eq!(
            table["providers"]["models"]["openai"]["trial"]["review_label"].as_str(),
            Some("keep"),
            "{after}"
        );
        assert_eq!(
            table["providers"]["models"]["openai"]["trial"]["model"].as_str(),
            Some("candidate")
        );
    }

    /// Current-schema files in the form a full save writes them, none holding
    /// a key the schema does not know.
    const CURRENT_FILES: [&str; 6] = [
        "schema_version = 4\n",
        "schema_version = 4\n\n# operator note\n[gateway]\nport = 9000\nhost = \"10.0.0.5\"\n\n\
         [providers.models.openai.trial]\nmodel = \"old\"\ntemperature = 0.25\n",
        "schema_version = 4\n\n[providers.models.anthropic.other]\nmodel = \"claude-a\"\n\n\
         [web_search]\nprovider = \"brave\"\nmax_results = 7\n",
        "schema_version = 4\n\n[providers.models.openai.trial]\nmodel = \"old\"\n\n\
         [providers.models.openai.\"gpt-4.1\"]\nmodel = \"gpt-4.1\"\n\n\
         [runtime.docker]\ncpu_limit = 2.5\n",
        "schema_version = 4\n\n[tools]\noptional = [\"web_search\"]\n\n\
         [proxy]\nenabled = true\nhttp_proxy = \"http://proxy.example:8080\"\n",
        "schema_version = 4\n\n[providers.models.azure.trial]\nmodel = \"old\"\n\
         deployment = \"prod\"\n\n[providers.models.ollama.local]\nmodel = \"llama\"\n",
    ];

    /// `contents` after one full save, the form the saver writes.
    async fn as_a_full_save_writes_it(dir: &std::path::Path, contents: &str) -> String {
        let path = dir.join("config.toml");
        std::fs::write(&path, contents).unwrap();
        let mut cfg = zeroclaw_config::migration::migrate_to_current(contents).unwrap();
        cfg.config_path = path.clone();
        cfg.loaded_from = Some(path.clone());
        cfg.save().await.unwrap();
        std::fs::read_to_string(&path).unwrap()
    }

    /// For a current-schema file with no unknown key, what `set_default`
    /// writes is byte for byte what the full save it replaced wrote.
    #[tokio::test]
    async fn set_default_writes_what_a_full_save_wrote_on_a_current_file() {
        let _env_guard = env_override_test_lock().await;
        let calls = [
            ("openai", "trial", Some("candidate"), None),
            ("openai", "trial", None, Some(0.9)),
            ("openai", "second", Some("m2"), Some(0.5)),
            ("anthropic", "fresh", Some("claude-x"), None),
            ("openai", "gpt-4.1", Some("gpt-4.1-mini"), None),
            ("azure", "trial", Some("candidate"), Some(0.75)),
        ];
        for file in CURRENT_FILES {
            let staging = TempDir::new().unwrap();
            let file = as_a_full_save_writes_it(staging.path(), file).await;
            for (family, alias, model, temperature) in calls {
                let tmp = TempDir::new().unwrap();
                let (cfg_path, tool) = tool_over_file(&tmp, &file);
                let mut args = json!({
                    "action": "set_default",
                    "model_provider": format!("{family}.{alias}"),
                });
                if let Some(model) = model {
                    args["model"] = json!(model);
                }
                if let Some(temperature) = temperature {
                    args["temperature"] = json!(temperature);
                }
                let result = tool.execute(args).await.unwrap();
                assert!(result.success, "{file}\n{family}.{alias}: {result:?}");
                let written = std::fs::read_to_string(&cfg_path).unwrap();

                // What the full save wrote: the strict load of the same file,
                // the same alias values, saved whole.
                let full = TempDir::new().unwrap();
                let full_path = full.path().join("config.toml");
                std::fs::write(&full_path, &file).unwrap();
                let mut cfg = zeroclaw_config::migration::migrate_to_current(&file).unwrap();
                cfg.config_path = full_path.clone();
                cfg.loaded_from = Some(full_path.clone());
                let entry = cfg.providers.models.ensure(family, alias).unwrap();
                if let Some(model) = model {
                    entry.model = Some(model.to_string());
                }
                if let Some(temperature) = temperature {
                    entry.temperature = Some(temperature);
                }
                cfg.save().await.unwrap();
                let saved_whole = std::fs::read_to_string(&full_path).unwrap();

                assert_eq!(
                    written, saved_whole,
                    "{family}.{alias} on\n{file}\nincremental:\n{written}\nfull save:\n{saved_whole}"
                );
            }
        }
    }
}

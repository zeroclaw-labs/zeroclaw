use crate::api_error::{ConfigApiCode, ConfigApiError};
use crate::schema::Config;
use crate::validation_warnings::{PRE_EXISTING_VALIDATION_ERROR, ValidationWarning};

const MAX_EDIT_BASELINE_DIAGNOSTICS: usize = 256;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticIdentity {
    code: ConfigApiCode,
    path: String,
    message: String,
}

impl From<&ConfigApiError> for DiagnosticIdentity {
    fn from(error: &ConfigApiError) -> Self {
        Self {
            code: error.code,
            path: error.path.clone().unwrap_or_default(),
            message: error.message.clone(),
        }
    }
}

pub(crate) struct ValidationPass<'a> {
    retained: &'a [DiagnosticIdentity],
    pub(crate) emit_notices: bool,
    stop_related: Vec<String>,
}

impl<'a> ValidationPass<'a> {
    pub(crate) fn strict() -> Self {
        Self::new(&[], true)
    }

    fn new(retained: &'a [DiagnosticIdentity], emit_notices: bool) -> Self {
        Self {
            retained,
            emit_notices,
            stop_related: Vec::new(),
        }
    }

    pub(crate) fn retains(&self, error: &ConfigApiError) -> bool {
        self.retained.contains(&DiagnosticIdentity::from(error))
    }

    pub(crate) fn helper(
        &mut self,
        result: anyhow::Result<()>,
        related: &[String],
    ) -> anyhow::Result<()> {
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                if error
                    .downcast_ref::<ConfigApiError>()
                    .is_some_and(|structured| self.retains(structured))
                {
                    return Ok(());
                }
                self.stop_related = related.to_vec();
                Err(error)
            }
        }
    }
}

macro_rules! retainable_bail {
    // A retained check must name its other inputs so their edits are not unrelated.
    ($pass:expr, $code:ident, $path:expr $(=> $diagnostic_related:expr)?, related = $related:expr, $($msg:tt)*) => {{
        let err = $crate::api_error::ConfigApiError::new(
            $crate::api_error::ConfigApiCode::$code,
            format!($($msg)*),
        )
        .with_path($path)$(.with_related_setting($diagnostic_related))?;
        $pass.helper(::std::result::Result::Err(::anyhow::Error::from(err)), $related)?;
    }};
    ($pass:expr, $code:ident, $path:expr, $($msg:tt)*) => {{
        let err = $crate::api_error::ConfigApiError::new(
            $crate::api_error::ConfigApiCode::$code,
            format!($($msg)*),
        )
        .with_path($path);
        if !$pass.retains(&err) {
            return Err(::anyhow::Error::from(err));
        }
    }};
}
pub(crate) use retainable_bail;

fn paths_overlap(left: &str, right: &str) -> bool {
    fn is_path_prefix(prefix: &str, path: &str) -> bool {
        path.strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('.') || suffix.starts_with('['))
    }

    left == right || is_path_prefix(left, right) || is_path_prefix(right, left)
}

fn split_list_index(path: &str, offset: usize) -> Option<(&str, usize, &str)> {
    let (collection, indexed) = path.split_at(offset);
    let indexed = indexed.strip_prefix('[')?;
    let (index, suffix) = indexed.split_once(']')?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let inner = if suffix.is_empty() {
        ""
    } else {
        suffix.strip_prefix('.')?
    };
    Some((collection, index.parse().ok()?, inner))
}

fn natural_keys(candidate: &Config, collection: &str) -> Option<Vec<String>> {
    use crate::traits::MapKeyKind;

    if Config::map_key_sections().iter().any(|section| {
        section.path == collection
            && section.kind == MapKeyKind::List
            && section.natural_key.is_some()
    }) {
        return candidate.get_map_keys(collection);
    }

    let name = collection
        .strip_prefix("plugins.entries.")?
        .strip_suffix(".tls_profiles")?;
    let mut entries = candidate
        .plugins
        .entries
        .iter()
        .filter(|entry| entry.name == name);
    let entry = entries.next()?;
    if entries.next().is_some() {
        return None;
    }
    Some(
        entry
            .tls_profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect(),
    )
}

fn edit_overlaps(candidate: &Config, diagnostic_path: &str, dirty: &str) -> bool {
    if paths_overlap(diagnostic_path, dirty) {
        return true;
    }
    // Natural keys may contain brackets, so locate a resolvable list boundary.
    for (offset, _) in diagnostic_path.match_indices('[').rev() {
        let Some((collection, index, inner)) = split_list_index(diagnostic_path, offset) else {
            continue;
        };
        let Some(keys) = natural_keys(candidate, collection) else {
            continue;
        };
        if !dirty
            .strip_prefix(collection)
            .is_some_and(|suffix| suffix.starts_with('.'))
        {
            return false;
        }
        let (prefix, field) = collection.rsplit_once('.').unwrap_or(("", collection));
        return match crate::helpers::route_vec_path(
            dirty,
            prefix,
            field,
            "",
            keys.iter()
                .enumerate()
                .map(|(index, key)| (index, key.as_str())),
        ) {
            crate::helpers::VecRoute::Hit {
                index: dirty_index,
                inner_name,
            } => {
                dirty_index == index
                    && (inner.is_empty()
                        || paths_overlap(inner, &inner_name)
                        || inner
                            .split_once('[')
                            .is_some_and(|(prefix, _)| paths_overlap(prefix, &inner_name)))
            }
            crate::helpers::VecRoute::Miss | crate::helpers::VecRoute::Ambiguous { .. } => true,
        };
    }
    // An unresolvable indexed path remains conservative for related edits.
    diagnostic_path
        .split_once('[')
        .is_some_and(|(prefix, _)| paths_overlap(prefix, dirty))
}

fn enumerate_baseline_diagnostics(baseline: &Config) -> Vec<DiagnosticIdentity> {
    let mut retained = Vec::new();
    loop {
        let mut pass = ValidationPass::new(&retained, false);
        let Err(error) = baseline.validate_with(&mut pass) else {
            break;
        };
        let Some(structured) = error.downcast_ref::<ConfigApiError>() else {
            break;
        };
        let identity = DiagnosticIdentity::from(structured);
        if identity.path.is_empty()
            || retained.contains(&identity)
            || retained.len() == MAX_EDIT_BASELINE_DIAGNOSTICS
        {
            break;
        }
        retained.push(identity);
    }
    retained
}

impl Config {
    /// Validate an editor candidate against its published pre-edit baseline.
    ///
    /// Structured diagnostics may be retained as warnings only when their
    /// exact code, path, and message already occur in `baseline`, neither the
    /// diagnostic nor the checks skipped at its site, including every other
    /// input the retained check reads, overlap a dirty path, and validation can
    /// continue past that site. New, dirty-related, pathless,
    /// unstructured, repeated, and baseline-overflow diagnostics fail closed.
    /// Indexed list diagnostics are matched against edited natural-key paths;
    /// unresolvable keys are treated as overlapping. A shifted index changes
    /// diagnostic identity, so a reordered or deleted entry may be rejected.
    /// Candidate and baseline values are never mutated or default-substituted.
    pub fn validate_edit_against(
        &self,
        baseline: &Config,
    ) -> Result<Vec<ValidationWarning>, ConfigApiError> {
        let mut retained = Vec::new();
        let mut baseline_diagnostics = None;
        let mut emit_notices = true;

        loop {
            let mut pass = ValidationPass::new(&retained, emit_notices);
            emit_notices = false;
            let Err(error) = self.validate_with(&mut pass) else {
                break;
            };
            let Some(structured) = error.downcast_ref::<ConfigApiError>() else {
                return Err(ConfigApiError::from_validation(error));
            };
            if structured.path.as_deref().is_none_or(str::is_empty) {
                return Err(ConfigApiError::from_validation(error));
            }
            let diagnostic = structured.clone();
            let identity = DiagnosticIdentity::from(structured);

            if retained.contains(&identity)
                || self
                    .dirty_paths
                    .iter()
                    .any(|dirty| edit_overlaps(self, &identity.path, dirty))
                || pass.stop_related.iter().any(|related| {
                    self.dirty_paths
                        .iter()
                        .any(|dirty| edit_overlaps(self, related, dirty))
                })
            {
                return Err(diagnostic);
            }

            let baseline_diagnostics = baseline_diagnostics
                .get_or_insert_with(|| enumerate_baseline_diagnostics(baseline));
            if !baseline_diagnostics.contains(&identity) {
                return Err(diagnostic);
            }
            retained.push(identity);
        }

        Ok(retained
            .into_iter()
            .map(|diagnostic| {
                ValidationWarning::new(
                    PRE_EXISTING_VALIDATION_ERROR,
                    diagnostic.message,
                    diagnostic.path,
                )
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_error::ConfigApiCode;
    use crate::providers::{ChannelRef, ModelProviderRef};
    use crate::schema::{
        AliasedAgentConfig, LarkConfig, OpenAIModelProviderConfig, PluginEntryConfig,
        RiskProfileConfig, SignalConfig, TelegramConfig, ToolCostRates,
    };

    fn validate_without_mutation(
        candidate: &Config,
        baseline: &Config,
    ) -> Result<Vec<ValidationWarning>, ConfigApiError> {
        let candidate_before = toml::to_string(candidate).expect("candidate serializes");
        let baseline_before = toml::to_string(baseline).expect("baseline serializes");
        let result = candidate.validate_edit_against(baseline);
        assert_eq!(
            toml::to_string(candidate).expect("candidate still serializes"),
            candidate_before,
            "edit validation must not mutate the candidate"
        );
        assert_eq!(
            toml::to_string(baseline).expect("baseline still serializes"),
            baseline_before,
            "edit validation must not mutate the baseline"
        );
        result
    }

    fn assert_error(
        result: Result<Vec<ValidationWarning>, ConfigApiError>,
        code: ConfigApiCode,
        path: Option<&str>,
    ) -> ConfigApiError {
        let error = result.expect_err("edit must be rejected");
        assert_eq!(error.code, code);
        assert_eq!(error.path.as_deref(), path);
        error
    }

    #[test]
    fn cost_rate_error_is_retained_only_for_unrelated_edits() {
        let path = "cost.rates.tools.web_search.per_call";
        let mut baseline = Config::default();
        baseline.cost.rates.tools.insert(
            "web_search".to_string(),
            ToolCostRates {
                per_call: Some(-1.0),
            },
        );

        let mut unrelated = baseline.clone();
        unrelated.mark_dirty("gateway.websocket_ping_interval_secs");
        let warnings = validate_without_mutation(&unrelated, &baseline)
            .expect("an unrelated edit must retain the baseline rate error");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, path);

        let mut related = baseline.clone();
        related.mark_dirty(path);
        assert_error(
            validate_without_mutation(&related, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some(path),
        );
    }

    #[test]
    fn retired_gemini_edit_diagnostics_are_independent() {
        const PROVIDER_PATH: &str = "providers.models.gemini_cli.home";
        const TOOL_PATH: &str = "gemini_cli.enabled";

        let mut provider_only = Config::default();
        provider_only.providers.models.gemini_cli.insert(
            "home".to_string(),
            crate::schema::GeminiCliModelProviderConfig::default(),
        );
        let mut tool_only = Config::default();
        tool_only.gemini_cli.enabled = true;

        let mut add_tool = provider_only.clone();
        add_tool.gemini_cli.enabled = true;
        add_tool.mark_dirty(TOOL_PATH);
        assert_error(
            validate_without_mutation(&add_tool, &provider_only),
            ConfigApiCode::ValidationFailed,
            Some(TOOL_PATH),
        );

        let mut add_provider = tool_only.clone();
        add_provider.providers.models.gemini_cli =
            provider_only.providers.models.gemini_cli.clone();
        add_provider.mark_dirty(PROVIDER_PATH);
        assert_error(
            validate_without_mutation(&add_provider, &tool_only),
            ConfigApiCode::ValidationFailed,
            Some(PROVIDER_PATH),
        );

        let mut both = provider_only.clone();
        both.gemini_cli.enabled = true;
        let mut unrelated_edit = both.clone();
        unrelated_edit.gateway.port = 17777;
        unrelated_edit.mark_dirty("gateway.port");
        let warnings = validate_without_mutation(&unrelated_edit, &both)
            .expect("unrelated edit retains both pre-existing diagnostics");
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(warnings[0].path, PROVIDER_PATH);
        assert_eq!(warnings[1].path, TOOL_PATH);
        assert!(
            warnings
                .iter()
                .all(|warning| warning.code == PRE_EXISTING_VALIDATION_ERROR)
        );

        provider_only.mark_dirty(TOOL_PATH);
        let warnings = validate_without_mutation(&provider_only, &both)
            .expect("disabling the retired tool can repair its own diagnostic");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].path, PROVIDER_PATH);
    }

    #[test]
    fn strict_goal_error_precedes_retired_gemini_diagnostics() {
        let mut config = config_with_valid_goal_verifier();
        config.goal.enabled = true;
        config.goal.verifier.model_provider = ModelProviderRef::from("openai.missing");
        config.gemini_cli.enabled = true;
        let goal_error = config
            .validate_goal_config()
            .expect_err("Goal verifier is dangling");
        let strict_error = config.validate().expect_err("both inputs are invalid");
        assert_eq!(
            ConfigApiError::from_validation(strict_error).path,
            ConfigApiError::from_validation(goal_error).path
        );
    }

    fn isolate_config_path(config: &mut Config) -> tempfile::TempDir {
        let tempdir = tempfile::tempdir().expect("temporary config directory");
        config.config_path = tempdir.path().join("config.toml");
        tempdir
    }

    fn config_with_valid_goal_verifier() -> Config {
        let mut config = Config::default();
        config
            .providers
            .models
            .openai
            .insert("default".to_string(), OpenAIModelProviderConfig::default());
        config.goal.verifier.model_provider = ModelProviderRef::from("openai.default");
        config
    }

    #[test]
    fn repairing_a_noncontinuable_error_can_require_a_batch() {
        let mut baseline = Config::default();
        baseline.users.insert(
            "u".into(),
            crate::schema::UserConfig {
                uid: Some(1000),
                permission_profiles: vec!["missing".into()],
                ..Default::default()
            },
        );
        baseline.permission_profiles.insert(
            "valid".into(),
            crate::schema::PermissionProfileConfig::default(),
        );
        baseline.security.otp.challenge_max_attempts = 0;

        let mut auth_only = baseline.clone();
        auth_only.users.get_mut("u").unwrap().permission_profiles = vec!["valid".into()];
        auth_only.mark_dirty("users.u.permission_profiles");
        let error = validate_without_mutation(&auth_only, &baseline).unwrap_err();
        assert_eq!(
            error.path.as_deref(),
            Some("security.otp.challenge_max_attempts"),
            "{error:?}"
        );

        let mut both = auth_only;
        both.security.otp.challenge_max_attempts =
            Config::default().security.otp.challenge_max_attempts;
        both.mark_dirty("security.otp.challenge_max_attempts");
        assert!(validate_without_mutation(&both, &baseline).is_ok());
    }

    #[test]
    fn p1_goal_enable_introducing_missing_verifier_is_rejected() {
        let baseline = Config::default();
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("goal.enabled", "true")
            .expect("goal.enabled is an editable property");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("goal.verifier.model_provider"),
        );
    }

    #[test]
    fn p3_goal_enable_with_resolvable_verifier_is_accepted() {
        let baseline = config_with_valid_goal_verifier();
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("goal.enabled", "true")
            .expect("goal.enabled is an editable property");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("a resolvable Goal verifier must remain valid");
        assert!(warnings.is_empty());
    }

    #[test]
    fn p5_later_dirty_error_is_not_masked_by_an_unrelated_baseline_error() {
        let mut baseline = Config::default();
        baseline.gateway.host.clear();
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("delegate.timeout_secs", "0")
            .expect("delegate.timeout_secs is an editable property");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("delegate.timeout_secs"),
        );
    }

    #[test]
    fn dashboard_sign_in_baseline_error_allows_unrelated_edit() {
        let mut baseline = Config::default();
        baseline.gateway.dashboard_sign_in.session_lifetime_secs = 0;
        let mut candidate = baseline.clone();
        candidate.scheduler.max_tasks += 1;
        candidate.mark_dirty("scheduler.max_tasks");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("an unrelated edit should retain the dashboard warning");
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].path,
            "gateway.dashboard_sign_in.session_lifetime_secs"
        );
    }

    #[test]
    fn dashboard_sign_in_activation_requires_a_valid_existing_lifetime() {
        let mut baseline = Config::default();
        baseline.gateway.dashboard_sign_in.session_lifetime_secs = 0;
        baseline.gateway.require_pairing = true;
        baseline.permission_profiles.insert(
            "operator".into(),
            crate::schema::PermissionProfileConfig::default(),
        );
        baseline.oidc.insert(
            "corp".into(),
            crate::schema::OidcConfig {
                issuer: "https://sso.example.com".into(),
                audience: "zeroclaw".into(),
                claim_path: "groups".into(),
                profile_map: [("staff".into(), "operator".into())].into_iter().collect(),
                ..crate::schema::OidcConfig::default()
            },
        );

        let mut candidate = baseline.clone();
        candidate.gateway.dashboard_sign_in.oidc.push("corp".into());
        candidate.mark_dirty("gateway.dashboard_sign_in.oidc");
        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("gateway.dashboard_sign_in.session_lifetime_secs"),
        );

        let mut repaired = candidate.clone();
        repaired.gateway.dashboard_sign_in.session_lifetime_secs = 28_800;
        repaired.mark_dirty("gateway.dashboard_sign_in.session_lifetime_secs");
        assert!(validate_without_mutation(&repaired, &baseline).is_ok());

        let mut enabled_baseline = baseline.clone();
        enabled_baseline
            .gateway
            .dashboard_sign_in
            .oidc
            .push("corp".into());
        let mut disabled = enabled_baseline.clone();
        disabled.gateway.dashboard_sign_in.oidc.clear();
        disabled.mark_dirty("gateway.dashboard_sign_in.oidc");
        let warnings = validate_without_mutation(&disabled, &enabled_baseline)
            .expect("disabling sign-in must remain possible while the lifetime is invalid");
        assert!(
            warnings.iter().any(|warning| {
                warning.path == "gateway.dashboard_sign_in.session_lifetime_secs"
            })
        );
    }

    #[test]
    fn dashboard_sign_in_repaired_lifetime_does_not_hide_a_new_error() {
        let mut baseline = Config::default();
        baseline.gateway.dashboard_sign_in.session_lifetime_secs = 0;
        let mut candidate = baseline.clone();
        candidate
            .gateway
            .dashboard_sign_in
            .oidc
            .push("missing".into());
        candidate.gateway.dashboard_sign_in.session_lifetime_secs = 28_800;
        candidate.mark_dirty("gateway.dashboard_sign_in.oidc");
        candidate.mark_dirty("gateway.dashboard_sign_in.session_lifetime_secs");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::DanglingReference,
            Some("gateway.dashboard_sign_in.oidc"),
        );
    }

    #[test]
    fn relay_dashboard_baseline_errors_allow_unrelated_edit() {
        let mut baseline = Config::default();
        baseline.relay.enabled = true;
        baseline.relay.url = "relay.example.com:443".into();
        baseline.relay.dashboard.enabled = true;
        let mut candidate = baseline.clone();
        candidate.scheduler.max_tasks += 1;
        candidate.mark_dirty("scheduler.max_tasks");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("an unrelated edit should retain the relay warnings");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.path == "relay.dashboard.domain")
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.path == "gateway.dashboard_sign_in.oidc")
        );
    }

    #[test]
    fn relay_dashboard_baseline_error_does_not_hide_a_new_error() {
        let mut baseline = Config::default();
        baseline.relay.enabled = true;
        baseline.relay.url = "relay.example.com:443".into();
        baseline.relay.dashboard.enabled = true;
        let mut candidate = baseline.clone();
        candidate.relay.dashboard.port = 0;
        candidate.mark_dirty("relay.dashboard.port");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("relay.dashboard.port"),
        );
    }

    #[test]
    fn enabling_relay_rejects_an_existing_invalid_dashboard_domain() {
        let mut baseline = Config::default();
        baseline.relay.url = "relay.example.com:443".into();
        baseline.relay.dashboard.enabled = true;
        let mut candidate = baseline.clone();
        candidate.relay.enabled = true;
        candidate.mark_dirty("relay.enabled");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::ValidationFailed,
            Some("relay.dashboard.domain"),
        );

        let mut repaired = baseline.clone();
        repaired.relay.dashboard.enabled = false;
        repaired.mark_dirty("relay.dashboard.enabled");
        let warnings = validate_without_mutation(&repaired, &baseline)
            .expect("disabling the dashboard removes the invalid configuration");
        assert!(warnings.is_empty());
    }

    #[test]
    fn p9_signal_helper_scope_blocks_a_dirty_sibling() {
        let mut baseline = Config::default();
        baseline.channels.signal.insert(
            "s".to_string(),
            SignalConfig {
                enabled: true,
                http_url: String::new(),
                account: "+15551234567".to_string(),
                ..SignalConfig::default()
            },
        );
        let mut candidate = baseline.clone();
        candidate
            .channels
            .signal
            .get_mut("s")
            .expect("Signal fixture exists")
            .account
            .clear();
        candidate.mark_dirty("channels.signal.s.account");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("channels.signal.s.http_url"),
        );
    }

    #[test]
    fn p10_goal_helper_scope_blocks_a_dirty_goal_sibling() {
        let mut baseline = Config::default();
        baseline.goal.default_cost_limit_usd = Some(-1.0);
        let mut candidate = baseline.clone();
        candidate.goal.verifier.model = Some("  ".to_string());
        candidate.mark_dirty("goal.verifier.model");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("goal.default_cost_limit_usd"),
        );
    }

    #[test]
    fn goal_scope_retains_existing_goal_error_for_unrelated_provider_edit() {
        // An unrelated provider edit retains an existing Goal verifier error.
        let mut baseline = config_with_valid_goal_verifier();
        baseline.goal.enabled = true;
        baseline.goal.verifier.model_provider = ModelProviderRef::from("openai.missing");
        let mut candidate = baseline.clone();
        candidate.mark_dirty("providers.models.openai.default.model");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("an unrelated provider edit must retain the baseline Goal error");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, "goal.verifier.model_provider");
    }

    #[test]
    fn goal_scope_rejects_retention_when_the_verifier_profile_is_dirty() {
        // A dirty verifier profile must not retain an invalid Goal budget.
        let mut baseline = config_with_valid_goal_verifier();
        baseline.goal.enabled = true;
        baseline.goal.default_cost_limit_usd = Some(-1.0);
        let mut candidate = baseline.clone();
        candidate.mark_dirty("providers.models.openai.default.model");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("goal.default_cost_limit_usd"),
        );
    }

    #[test]
    fn p11_unstructured_baseline_error_remains_fatal() {
        let mut baseline = Config::default();
        baseline.security.otp.token_ttl_secs = 100;
        baseline.security.otp.cache_valid_secs = 50;
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("gateway.websocket_ping_interval_secs", "45")
            .expect("gateway ping interval is an editable property");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::ValidationFailed,
            None,
        );
    }

    fn malformed_plugin_baseline() -> Config {
        let mut config = Config::default();
        config.plugins.entries.push(PluginEntryConfig {
            name: "p".to_string(),
            egress_hosts: vec!["https://api.example.com".to_string()],
            ..PluginEntryConfig::default()
        });
        config
    }

    #[test]
    fn p12_noncontinuable_plugin_host_error_blocks_a_dirty_dependent_sibling() {
        let baseline = malformed_plugin_baseline();
        let mut candidate = baseline.clone();
        candidate.plugins.entries[0]
            .egress_allow_private
            .push("127.0.0.1".to_string());
        candidate.mark_dirty("plugins.entries.p.egress_allow_private");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidFormat,
            Some("plugins.entries.p.egress_hosts"),
        );
    }

    #[test]
    fn p12_noncontinuable_plugin_host_error_blocks_an_unrelated_edit() {
        let baseline = malformed_plugin_baseline();
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("gateway.websocket_ping_interval_secs", "45")
            .expect("gateway ping interval is an editable property");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidFormat,
            Some("plugins.entries.p.egress_hosts"),
        );
    }

    #[test]
    fn p13_new_cross_path_typed_memory_error_is_rejected() {
        let mut baseline = Config::default();
        baseline.memory.types.enabled = true;
        baseline.memory.backend = "sqlite".to_string();
        let mut candidate = baseline.clone();
        candidate.memory.backend = "none".to_string();
        candidate.mark_dirty("memory.backend");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidFormat,
            Some("memory.types.enabled"),
        );
    }

    #[test]
    fn p14_array_element_diagnostic_overlaps_its_dirty_parent() {
        let mut baseline = Config::default();
        baseline
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        baseline
            .providers
            .models
            .openai
            .insert("default".to_string(), OpenAIModelProviderConfig::default());
        baseline.agents.insert(
            "a".to_string(),
            AliasedAgentConfig {
                channels: vec![ChannelRef::from("telegram.missing")],
                model_provider: ModelProviderRef::from("openai.default"),
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        let mut candidate = baseline.clone();
        candidate.mark_dirty("agents.a.channels");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::DanglingReference,
            Some("agents.a.channels[0]"),
        );
    }

    #[test]
    fn p16_valid_edit_has_no_retained_validation_warning() {
        let baseline = Config::default();
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("gateway.websocket_ping_interval_secs", "45")
            .expect("gateway ping interval is an editable property");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("a valid edit against a valid baseline must pass");
        assert!(warnings.is_empty());
    }

    #[test]
    fn p23_strict_validation_preserves_the_first_error_exactly() {
        let mut config = Config::default();
        config.gateway.host.clear();
        config.delegate.timeout_secs = 0;
        let before = toml::to_string(&config).expect("config serializes");

        let error = config
            .validate()
            .expect_err("strict validation must retain first-error behavior");
        assert_eq!(
            error.to_string(),
            "[required_field_empty] gateway.host must not be empty (gateway.host)"
        );
        assert_eq!(format!("{error:#}"), error.to_string());
        let structured = error
            .downcast_ref::<ConfigApiError>()
            .expect("gateway.host remains a structured validation error");
        assert_eq!(structured.code, ConfigApiCode::RequiredFieldEmpty);
        assert_eq!(structured.path.as_deref(), Some("gateway.host"));
        assert_eq!(
            toml::to_string(&config).expect("config still serializes"),
            before,
            "strict validation must not mutate the config"
        );
    }

    #[test]
    fn p27_diagnostic_beyond_the_baseline_bound_fails_closed() {
        let mut baseline = config_with_valid_goal_verifier();
        for index in 0..300 {
            baseline
                .model_routes
                .push(model_route(&format!("r{index:03}"), ""));
        }
        let mut candidate = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut candidate);
        candidate
            .set_prop_persistent("gateway.websocket_ping_interval_secs", "45")
            .expect("gateway ping interval is an editable property");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("model_routes[256].model"),
        );
    }

    #[test]
    fn trusted_dm_user_baseline_error_blocks_unrelated_edit() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.channels.telegram.insert(
            "home".into(),
            TelegramConfig {
                bot_token: "tok".into(),
                trusted_dm_users: vec!["@user".into()],
                ..Default::default()
            },
        );
        let mut unrelated = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut unrelated);
        unrelated
            .set_prop_persistent("gateway.websocket_ping_interval_secs", "45")
            .expect("gateway ping interval is an editable property");
        assert_error(
            validate_without_mutation(&unrelated, &baseline),
            ConfigApiCode::InvalidFormat,
            Some("channels.telegram.home.trusted_dm_users[0]"),
        );

        let mut repaired = baseline.clone();
        repaired
            .channels
            .telegram
            .get_mut("home")
            .unwrap()
            .trusted_dm_users = vec!["111111111".into()];
        repaired.mark_dirty("channels.telegram.home.trusted_dm_users");
        assert!(
            validate_without_mutation(&repaired, &baseline)
                .expect("repairing the grant must be accepted")
                .is_empty()
        );
    }

    #[test]
    fn required_credential_helper_scope_retains_unrelated_and_blocks_sibling() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.channels.lark.insert(
            "probe".into(),
            LarkConfig {
                enabled: true,
                app_secret: "s".into(),
                ..Default::default()
            },
        );
        let mut unrelated = baseline.clone();
        let _config_tempdir = isolate_config_path(&mut unrelated);
        unrelated
            .set_prop_persistent("gateway.websocket_ping_interval_secs", "45")
            .expect("gateway ping interval is an editable property");
        let warnings = validate_without_mutation(&unrelated, &baseline)
            .expect("an unrelated edit can retain the missing credential warning");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, "channels.lark.probe.app_id");

        let mut sibling = baseline.clone();
        sibling
            .channels
            .lark
            .get_mut("probe")
            .unwrap()
            .app_secret
            .clear();
        sibling.mark_dirty("channels.lark.probe.app_secret");
        assert_error(
            validate_without_mutation(&sibling, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("channels.lark.probe.app_id"),
        );
    }

    #[test]
    fn cross_field_input_edit_rejects_retained_mdns_ttl_error() {
        // The announce interval is another input of the unchanged TTL diagnostic.
        let mut baseline = Config::default();
        baseline.nodes.mdns.peer_ttl_secs = 30;
        baseline.nodes.mdns.announce_interval_secs = 60;
        let mut candidate = baseline.clone();
        candidate.nodes.mdns.announce_interval_secs = 120;
        candidate.mark_dirty("nodes.mdns.announce_interval_secs");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("nodes.mdns.peer_ttl_secs"),
        );
    }

    #[test]
    fn unrelated_edit_retains_mdns_ttl_error_as_warning() {
        // A scheduler edit does not participate in the failing TTL relation.
        let mut baseline = Config::default();
        baseline.nodes.mdns.peer_ttl_secs = 30;
        baseline.nodes.mdns.announce_interval_secs = 60;
        let mut candidate = baseline.clone();
        candidate.scheduler.max_tasks = baseline.scheduler.max_tasks + 1;
        candidate.mark_dirty("scheduler.max_tasks");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("unrelated edit retains the existing TTL diagnostic");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, "nodes.mdns.peer_ttl_secs");
    }

    #[test]
    fn repairing_mdns_announce_interval_saves_without_warning() {
        // Repairing the related input removes the baseline error completely.
        let mut baseline = Config::default();
        baseline.nodes.mdns.peer_ttl_secs = 30;
        baseline.nodes.mdns.announce_interval_secs = 60;
        let mut candidate = baseline.clone();
        candidate.nodes.mdns.announce_interval_secs = 20;
        candidate.mark_dirty("nodes.mdns.announce_interval_secs");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("a repaired TTL relation must validate");
        assert!(warnings.is_empty());
    }

    #[test]
    fn final_state_mdns_repair_across_both_fields_saves() {
        // A multi-field edit is checked as one valid final state, not intermediate states.
        let mut baseline = Config::default();
        baseline.nodes.mdns.peer_ttl_secs = 30;
        baseline.nodes.mdns.announce_interval_secs = 60;
        let mut candidate = baseline.clone();
        candidate.nodes.mdns.announce_interval_secs = 120;
        candidate.nodes.mdns.peer_ttl_secs = 240;
        candidate.mark_dirty("nodes.mdns.announce_interval_secs");
        candidate.mark_dirty("nodes.mdns.peer_ttl_secs");

        let warnings = validate_without_mutation(&candidate, &baseline)
            .expect("the valid final TTL relation must validate");
        assert!(warnings.is_empty());
    }

    #[test]
    fn typed_memory_flag_edit_rejects_retained_agent_backend_error() {
        // Both global typed-memory flags participate in the agent-backend diagnostic.
        let mut baseline = config_with_valid_goal_verifier();
        baseline.memory.backend = "sqlite".to_string();
        baseline.memory.types.enabled = true;
        baseline.memory.consolidation_extract_facts = false;
        baseline
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        let mut agent = AliasedAgentConfig {
            model_provider: ModelProviderRef::from("openai.default"),
            risk_profile: "default".into(),
            ..AliasedAgentConfig::default()
        };
        agent.memory.backend = crate::multi_agent::MemoryBackendKind::Markdown;
        baseline.agents.insert("a".to_string(), agent);
        let mut candidate = baseline.clone();
        candidate.memory.consolidation_extract_facts = true;
        candidate.mark_dirty("memory.consolidation_extract_facts");

        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::InvalidFormat,
            Some("agents.a.memory.backend"),
        );

        let mut unrelated = baseline.clone();
        unrelated.scheduler.max_tasks = baseline.scheduler.max_tasks + 1;
        unrelated.mark_dirty("scheduler.max_tasks");
        let warnings = validate_without_mutation(&unrelated, &baseline)
            .expect("an unrelated scheduler edit retains the agent-backend error");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, "agents.a.memory.backend");
    }

    fn config_with_valid_editable_agent() -> Config {
        let mut config = config_with_valid_goal_verifier();
        config
            .risk_profiles
            .insert("default".into(), RiskProfileConfig::default());
        config.agents.insert(
            "a".into(),
            AliasedAgentConfig {
                model_provider: ModelProviderRef::from("openai.default"),
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    fn scheduler_edit(baseline: &Config) -> Config {
        let mut candidate = baseline.clone();
        candidate.scheduler.max_tasks += 1;
        candidate.mark_dirty("scheduler.max_tasks");
        candidate
    }

    #[test]
    fn editor_retains_precheck_timeout_once_without_retaining_a_related_edit() {
        let path = "agents.a.precheck.timeout_secs";
        let mut baseline = config_with_valid_editable_agent();
        baseline.agents.get_mut("a").unwrap().precheck.timeout_secs = 0;

        let warnings = validate_without_mutation(&scheduler_edit(&baseline), &baseline)
            .expect("unrelated edit retains the precheck diagnostic once");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, path);

        let mut related = baseline.clone();
        related.mark_dirty(path);
        assert_error(
            validate_without_mutation(&related, &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some(path),
        );
    }

    #[test]
    fn editor_retains_unrelated_channel_error_while_scoped_validator_stays_strict() {
        let path = "agents.a.channels[0]";
        let mut baseline = config_with_valid_editable_agent();
        let valid = baseline.agents["a"].clone();
        baseline.agents.insert("b".into(), valid);
        baseline.agents.get_mut("a").unwrap().channels = vec![ChannelRef::from("telegram.missing")];

        let warnings = validate_without_mutation(&scheduler_edit(&baseline), &baseline)
            .expect("unrelated edit retains the missing channel diagnostic");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, path);

        let mut related = baseline.clone();
        related.mark_dirty("channels.telegram.missing");
        assert_error(
            validate_without_mutation(&related, &baseline),
            ConfigApiCode::DanglingReference,
            Some(path),
        );
        let strict = ConfigApiError::from_validation(baseline.validate_agent("a").unwrap_err());
        assert_eq!(strict.code, ConfigApiCode::DanglingReference);
        assert_eq!(strict.path.as_deref(), Some(path));
        baseline
            .validate_agent("b")
            .expect("valid sibling remains valid");
    }

    #[test]
    fn editor_never_retains_a_grant_to_a_missing_agent() {
        let mut baseline = config_with_valid_editable_agent();
        baseline
            .agents
            .get_mut("a")
            .unwrap()
            .workspace
            .read_memory_from = vec![crate::multi_agent::MemoryGrant::Agent("missing".into())];

        assert_error(
            validate_without_mutation(&scheduler_edit(&baseline), &baseline),
            ConfigApiCode::DanglingReference,
            Some("agents.a.workspace.read_memory_from[0]"),
        );
    }

    #[test]
    fn editor_rejects_password_auth_without_pairing_and_allows_either_repair() {
        let path = "security.password_auth.enabled";
        let mut baseline = Config::default();
        baseline.security.password_auth.enabled = true;
        baseline.gateway.require_pairing = false;
        assert_error(
            validate_without_mutation(&scheduler_edit(&baseline), &baseline),
            ConfigApiCode::ValidationFailed,
            Some(path),
        );

        let mut pairing_repair = baseline.clone();
        pairing_repair.gateway.require_pairing = true;
        pairing_repair.mark_dirty("gateway.require_pairing");
        assert!(
            validate_without_mutation(&pairing_repair, &baseline)
                .expect("enabling pairing repairs the config")
                .is_empty()
        );

        let mut password_repair = baseline.clone();
        password_repair.security.password_auth.enabled = false;
        password_repair.mark_dirty(path);
        assert!(
            validate_without_mutation(&password_repair, &baseline)
                .expect("disabling password authentication repairs the config")
                .is_empty()
        );

        baseline.gateway.dashboard_sign_in.session_lifetime_secs = 0;
        let strict = ConfigApiError::from_validation(baseline.validate().unwrap_err());
        assert_eq!(strict.path.as_deref(), Some(path));
    }

    #[test]
    fn editor_retained_memory_error_does_not_mask_new_password_auth_failure() {
        let mut baseline = Config::default();
        baseline.memory.types.enabled = true;
        baseline.memory.backend = "none".into();
        baseline.security.password_auth.enabled = true;
        baseline.gateway.require_pairing = true;

        let mut candidate = baseline.clone();
        candidate.gateway.require_pairing = false;
        candidate.mark_dirty("gateway.require_pairing");
        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::ValidationFailed,
            Some("security.password_auth.enabled"),
        );

        let warnings = validate_without_mutation(&scheduler_edit(&baseline), &baseline)
            .expect("the unrelated memory error is still retainable");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, "memory.types.enabled");
    }

    #[test]
    fn editor_never_retains_memory_rerank_validation_failure() {
        let mut baseline = Config::default();
        baseline.memory.candidate_multiplier = 0;
        assert_error(
            validate_without_mutation(&scheduler_edit(&baseline), &baseline),
            ConfigApiCode::InvalidNumericRange,
            Some("memory.candidate_multiplier"),
        );
    }

    #[test]
    fn strict_validation_keeps_mdns_ttl_diagnostic_identity() {
        // Adding related metadata must not alter strict validation's original diagnostic.
        let mut config = Config::default();
        config.nodes.mdns.peer_ttl_secs = 30;
        config.nodes.mdns.announce_interval_secs = 60;

        let error = config.validate().expect_err("the TTL relation is invalid");
        let structured = error
            .downcast_ref::<ConfigApiError>()
            .expect("the TTL diagnostic remains structured");
        assert_eq!(structured.code, ConfigApiCode::InvalidNumericRange);
        assert_eq!(structured.path.as_deref(), Some("nodes.mdns.peer_ttl_secs"));
        assert_eq!(
            structured.message,
            "nodes.mdns.peer_ttl_secs must be greater than nodes.mdns.announce_interval_secs"
        );
    }

    fn model_route(hint: &str, model: &str) -> crate::schema::ModelRouteConfig {
        crate::schema::ModelRouteConfig {
            hint: hint.into(),
            model_provider: "openai.default".into(),
            model: model.into(),
            ..Default::default()
        }
    }

    fn assert_route_warning(result: Result<Vec<ValidationWarning>, ConfigApiError>) {
        let warnings = result.expect("unrelated edit retains the route diagnostic");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, PRE_EXISTING_VALIDATION_ERROR);
        assert_eq!(warnings[0].path, "model_routes[0].model");
    }

    #[test]
    fn natural_key_edit_of_invalid_route_is_rejected() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.model_routes.push(model_route("reasoning", ""));
        let mut candidate = baseline.clone();
        candidate
            .set_prop_persistent("model_routes.reasoning.model", "  ")
            .unwrap();
        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("model_routes[0].model"),
        );
    }

    #[test]
    fn natural_key_edit_of_another_route_keeps_warning() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.model_routes = vec![model_route("reasoning", ""), model_route("fast", "m")];
        let mut candidate = baseline.clone();
        candidate
            .set_prop_persistent("model_routes.fast.model", "m2")
            .unwrap();
        assert_route_warning(validate_without_mutation(&candidate, &baseline));
    }

    #[test]
    fn natural_key_routing_uses_the_longest_dotted_hint() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.model_routes = vec![
            model_route("reasoning", ""),
            model_route("reasoning.deep", "m"),
        ];
        let mut other = baseline.clone();
        other
            .set_prop_persistent("model_routes.reasoning.deep.model", "m2")
            .unwrap();
        assert_route_warning(validate_without_mutation(&other, &baseline));

        let mut invalid = baseline.clone();
        invalid
            .set_prop_persistent("model_routes.reasoning.model", "  ")
            .unwrap();
        assert_error(
            validate_without_mutation(&invalid, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("model_routes[0].model"),
        );
    }

    #[test]
    fn nested_tls_natural_key_edits_identify_the_profile() {
        use crate::schema::PluginTlsProfileConfig;

        let profile = |name: &str| PluginTlsProfileConfig {
            name: name.into(),
            hosts: vec!["example.test".into()],
            system_roots: true,
            custom_ca_secret: None,
            client_certificate_secret: None,
            client_private_key_secret: None,
        };
        let mut first = profile("a");
        first.client_certificate_secret = Some("client_cert".into());
        let mut baseline = Config::default();
        baseline.plugins.entries.push(PluginEntryConfig {
            name: "p".into(),
            egress_hosts: vec!["example.test".into()],
            tls_profiles: vec![first, profile("b")],
            ..Default::default()
        });
        let mut invalid = baseline.clone();
        let invalid_path = "plugins.entries.p.tls_profiles.a.client_private_key_secret";
        if invalid.set_prop_persistent(invalid_path, "").is_err() {
            invalid = baseline.clone();
            invalid.mark_dirty(invalid_path);
            eprintln!("nested TLS property is not settable; tested its dirty-path spelling");
        }
        assert_error(
            validate_without_mutation(&invalid, &baseline),
            ConfigApiCode::InvalidFormat,
            Some("plugins.entries.p.tls_profiles[0]"),
        );

        let mut other = baseline.clone();
        let other_path = "plugins.entries.p.tls_profiles.b.hosts";
        if other
            .set_prop_persistent(other_path, "example.test")
            .is_err()
        {
            other = baseline.clone();
            other.mark_dirty(other_path);
        }
        let warnings = validate_without_mutation(&other, &baseline).unwrap();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].path, "plugins.entries.p.tls_profiles[0]");
    }

    #[test]
    fn nested_tls_natural_keys_with_brackets_preserve_edit_scope() {
        use crate::schema::PluginTlsProfileConfig;

        for instance in ["plugin[1]", "plugin[name]"] {
            let profile = |name: &str| PluginTlsProfileConfig {
                name: name.into(),
                hosts: vec!["example.test".into()],
                system_roots: true,
                custom_ca_secret: None,
                client_certificate_secret: None,
                client_private_key_secret: None,
            };
            let mut first = profile("a");
            first.client_certificate_secret = Some("client_cert".into());
            let mut baseline = Config::default();
            baseline.plugins.entries.push(PluginEntryConfig {
                name: instance.into(),
                egress_hosts: vec!["example.test".into()],
                tls_profiles: vec![first, profile("b")],
                ..Default::default()
            });
            baseline.plugins.entries.push(PluginEntryConfig {
                name: "plugin[other]".into(),
                egress_hosts: vec!["example.test".into()],
                tls_profiles: vec![profile("a")],
                ..Default::default()
            });

            let mut edited = baseline.clone();
            edited.mark_dirty(&format!(
                "plugins.entries.{instance}.tls_profiles.a.client_private_key_secret"
            ));
            assert_error(
                validate_without_mutation(&edited, &baseline),
                ConfigApiCode::InvalidFormat,
                Some(&format!("plugins.entries.{instance}.tls_profiles[0]")),
            );

            let mut other = baseline.clone();
            other.mark_dirty(&format!("plugins.entries.{instance}.tls_profiles.b.hosts"));
            let warnings = validate_without_mutation(&other, &baseline).unwrap();
            assert_eq!(warnings.len(), 1);
            assert_eq!(
                warnings[0].path,
                format!("plugins.entries.{instance}.tls_profiles[0]")
            );
            assert!(edit_overlaps(
                &baseline,
                &format!("plugins.entries.{instance}.tls_profiles[0].hosts[0]"),
                &format!("plugins.entries.{instance}.tls_profiles.a.hosts.primary"),
            ));

            let mut other_instance = baseline.clone();
            other_instance.mark_dirty("plugins.entries.plugin[other].tls_profiles.a.hosts");
            let warnings = validate_without_mutation(&other_instance, &baseline).unwrap();
            assert_eq!(warnings.len(), 1);
        }
    }

    #[test]
    fn unresolved_natural_key_edits_fail_closed() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.model_routes.push(model_route("reasoning", ""));
        for dirty in ["model_routes.unknown.model", "model_routes.reasoning"] {
            let mut candidate = baseline.clone();
            candidate.mark_dirty(dirty);
            assert_error(
                validate_without_mutation(&candidate, &baseline),
                ConfigApiCode::RequiredFieldEmpty,
                Some("model_routes[0].model"),
            );
        }
        let mut duplicate = baseline.clone();
        duplicate.model_routes.push(model_route("reasoning", "m"));
        duplicate.mark_dirty("model_routes.reasoning.model");
        assert_error(
            validate_without_mutation(&duplicate, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("model_routes[0].model"),
        );
        let mut unrelated = baseline.clone();
        unrelated.mark_dirty("scheduler.max_tasks");
        assert_route_warning(validate_without_mutation(&unrelated, &baseline));
    }

    #[test]
    fn shifted_list_diagnostic_identity_is_rejected() {
        let mut baseline = config_with_valid_goal_verifier();
        baseline.model_routes = vec![model_route("first", "m"), model_route("reasoning", "")];
        let mut candidate = baseline.clone();
        candidate.model_routes.remove(0);
        candidate.mark_dirty("model_routes.first");
        assert_error(
            validate_without_mutation(&candidate, &baseline),
            ConfigApiCode::RequiredFieldEmpty,
            Some("model_routes[0].model"),
        );
    }

    #[test]
    fn natural_key_resolver_covers_configured_list_sections() {
        use std::collections::BTreeSet;

        use crate::traits::MapKeyKind;

        let mut config = Config::default();
        config.model_routes.push(model_route("route", "m"));
        config
            .embedding_routes
            .push(crate::schema::EmbeddingRouteConfig {
                hint: "embedding".into(),
                ..Default::default()
            });
        config.mcp.servers.push(crate::schema::McpServerConfig {
            name: "server".into(),
            ..Default::default()
        });
        config.plugins.entries.push(PluginEntryConfig {
            name: "plugin".into(),
            tls_profiles: vec![crate::schema::PluginTlsProfileConfig {
                name: "profile".into(),
                hosts: Vec::new(),
                system_roots: true,
                custom_ca_secret: None,
                client_certificate_secret: None,
                client_private_key_secret: None,
            }],
            ..Default::default()
        });
        config
            .a2a
            .client
            .peers
            .push(crate::multi_agent::A2aClientPeerConfig {
                name: "peer".into(),
                ..Default::default()
            });
        for (path, expected) in [
            ("model_routes", "route"),
            ("embedding_routes", "embedding"),
            ("mcp.servers", "server"),
            ("plugins.entries", "plugin"),
            ("plugins.entries.plugin.tls_profiles", "profile"),
            ("a2a.client.peers", "peer"),
        ] {
            assert_eq!(
                natural_keys(&config, path),
                Some(vec![expected.to_string()])
            );
        }
        assert_eq!(natural_keys(&config, "a2a_client.peers"), None);
        assert_eq!(
            config.get_map_keys("a2a.client.peers"),
            Some(vec!["peer".to_string()])
        );
        assert_eq!(config.get_map_keys("a2a_client.peers"), None);
        let sections: BTreeSet<_> = Config::map_key_sections()
            .into_iter()
            .filter(|section| section.kind == MapKeyKind::List && section.natural_key.is_some())
            .map(|section| section.path)
            .collect();
        assert_eq!(
            sections,
            BTreeSet::from([
                "a2a.client.peers",
                "embedding_routes",
                "mcp.servers",
                "model_routes",
                "plugins.entries",
            ])
        );
    }
}

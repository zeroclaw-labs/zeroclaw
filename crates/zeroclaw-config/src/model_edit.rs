//! Compare the inputs of a supervised model edit with the original installation.
//! A normal dirty write preserves unrelated changes. A changed endpoint or
//! selector, though, would give the next turn different behavior after restart.
use crate::schema::Config;
use crate::secrets::SecretStore;

/// Stable refusal kinds from [`Config::check_model_edit_base`].
///
/// `zeroclaw-config` cannot depend on `zeroclaw-i18n`, so the RPC boundary
/// translates [`Self::fluent_key`] into the caller's language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModelEditError {
    #[error("cannot change a model selection owned by the environment")]
    EnvironmentOwned,
    #[error("cannot change a provider setting owned by the environment")]
    ProfileEnvironmentOwned,
    #[error("cannot verify current model settings on disk")]
    VerifyDisk,
    #[error("cannot parse model settings on disk")]
    ParseDisk,
    #[error("agent selection changed on disk, reload before editing")]
    AgentSelectionDrift,
    #[error("cannot restore original model settings")]
    RestoreSettings,
    #[error("missing config directory")]
    MissingConfigDir,
    #[error("cannot verify model route credentials on disk")]
    RouteCredentials,
    #[error("model routes changed on disk, reload before editing")]
    RoutesDrift,
    #[error("provider reference changed on disk, reload before editing")]
    ProviderReferenceDrift,
    #[error("missing provider profile")]
    MissingProviderProfile,
    #[error("cannot verify provider credentials on disk")]
    ProviderCredentials,
    #[error("provider settings changed on disk, reload before editing")]
    ProviderSettingsDrift,
    #[error("checking model edit inputs")]
    CheckInputs,
    #[error("cannot compare model settings")]
    CompareSettings,
}

impl ModelEditError {
    /// Fluent key for the user-facing `config/set` refusal.
    pub const fn fluent_key(self) -> &'static str {
        match self {
            Self::EnvironmentOwned => "rpc-model-edit-environment-owned",
            Self::ProfileEnvironmentOwned => "rpc-model-edit-profile-environment-owned",
            Self::VerifyDisk => "rpc-model-edit-verify-disk",
            Self::ParseDisk => "rpc-model-edit-parse-disk",
            Self::AgentSelectionDrift => "rpc-model-edit-agent-selection-drift",
            Self::RestoreSettings => "rpc-model-edit-restore-settings",
            Self::MissingConfigDir => "rpc-model-edit-missing-config-dir",
            Self::RouteCredentials => "rpc-model-edit-route-credentials",
            Self::RoutesDrift => "rpc-model-edit-routes-drift",
            Self::ProviderReferenceDrift => "rpc-model-edit-provider-reference-drift",
            Self::MissingProviderProfile => "rpc-model-edit-missing-provider-profile",
            Self::ProviderCredentials => "rpc-model-edit-provider-credentials",
            Self::ProviderSettingsDrift => "rpc-model-edit-provider-settings-drift",
            Self::CheckInputs => "rpc-model-edit-check-inputs",
            Self::CompareSettings => "rpc-model-edit-compare-settings",
        }
    }
}

impl Config {
    /// Check the persisted inputs to one direct agent selection, under the
    /// existing config writer. Do not resolve external credentials on read.
    pub async fn check_model_edit_base(
        &self,
        alias: &str,
        target: &str,
    ) -> Result<(), ModelEditError> {
        if self.prop_is_env_overridden(&format!("agents.{alias}.model_provider")) {
            return Err(ModelEditError::EnvironmentOwned);
        }
        self.check_model_inputs(Some(alias), target).await
    }

    /// Verify the selected shared profile without comparing an unrelated agent.
    pub async fn check_profile_edit_base(
        &self,
        path: &str,
        target: &str,
    ) -> Result<(), ModelEditError> {
        if self.prop_is_env_overridden(path) {
            return Err(ModelEditError::ProfileEnvironmentOwned);
        }
        self.check_model_inputs(None, target).await
    }

    async fn check_model_inputs(
        &self,
        alias: Option<&str>,
        target: &str,
    ) -> Result<(), ModelEditError> {
        let raw = match tokio::fs::read_to_string(&self.config_path).await {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.loaded_from.is_none() => {
                return Ok(());
            }
            Err(_) => return Err(ModelEditError::VerifyDisk),
        };
        let mut source = Box::new(self.clone());
        let (alias, target) = (alias.map(str::to_owned), target.to_owned());
        tokio::task::spawn_blocking(move || {
            // Parse errors can quote the offending TOML line. The guard's
            // errors are returned to the caller through config/set.
            let mut disk = Box::new(
                crate::migration::migrate_to_current(&raw).map_err(|_| ModelEditError::ParseDisk)?,
            );
            if let Some(alias) = alias
                && disk.agent(&alias).map(|a| &a.model_provider)
                != source.agent(&alias).map(|a| &a.model_provider)
            {
                return Err(ModelEditError::AgentSelectionDrift);
            }
            // Unwind environment injection first, then restore op:// references.
            // Compare these references literally, without executing a subprocess.
            let overrides = std::mem::take(&mut source.pre_override_snapshots);
            let external = std::mem::take(&mut source.onepassword_reference_snapshots);
            let restore = |config: &mut Config, prefix: &str| -> Result<(), ModelEditError> {
                for (path, original) in overrides.iter().chain(&external) {
                    if path.starts_with(prefix) {
                        config
                            .set_prop(path, original)
                            .map_err(|_| ModelEditError::RestoreSettings)?;
                    }
                }
                Ok(())
            };
            restore(&mut source, "model_routes.")?;
            let root = source
                .config_path
                .parent()
                .ok_or(ModelEditError::MissingConfigDir)?;
            // Use the same #[secret] traversal as normal loading, scoped to
            // the selected dependency graph and without resolving op://.
            let store = SecretStore::for_local_comparison(root, disk.secrets.encrypt);
            let mut pending = vec![target];
            for route in &mut disk.model_routes {
                route
                    .decrypt_secrets(&store)
                    .map_err(|_| ModelEditError::RouteCredentials)?;
                pending.push(route.model_provider.clone());
            }
            if serde_json::to_value(&disk.model_routes).map_err(|_| ModelEditError::CompareSettings)?
                != serde_json::to_value(&source.model_routes)
                    .map_err(|_| ModelEditError::CompareSettings)?
            {
                return Err(ModelEditError::RoutesDrift);
            }
            // Route construction also uses the target's transitive fallbacks.
            // Ignore unrelated profiles, even when they have changed on disk.
            let mut visited = std::collections::HashSet::new();
            let saved = &mut disk.providers.models;
            while let Some(key) = pending.pop() {
                let resolve = |c: &crate::providers::ModelProviders| {
                    c.find_by_name(key.trim())
                        .map(|(family, name, _)| (family, name))
                };
                let resolved = resolve(saved);
                if resolved != resolve(&source.providers.models) {
                    return Err(ModelEditError::ProviderReferenceDrift);
                }
                let Some((family, name)) = resolved else {
                    continue;
                };
                if !visited.insert((family, name.clone())) {
                    continue;
                }
                if !overrides.is_empty() || !external.is_empty() {
                    restore(
                        &mut source,
                        &format!("providers.models.{family}.{name}."),
                    )?;
                }
                macro_rules! unchanged {
                    ($(($field:ident, $kind:literal, $ty:ty)),+ $(,)?) => {
                        match family {
                            $($kind => {
                                let profile = saved.$field.get_mut(&name).ok_or(ModelEditError::MissingProviderProfile)?;
                                profile.decrypt_secrets(&store)
                                    .map_err(|_| ModelEditError::ProviderCredentials)?;
                                pending.extend(profile.base.fallback.iter().map(ToString::to_string));
                                serde_json::to_value(profile).map_err(|_| ModelEditError::CompareSettings)?
                                    == serde_json::to_value(source.providers.models.$field.get(&name))
                                        .map_err(|_| ModelEditError::CompareSettings)?
                            },)+
                            _ => false,
                        }
                    };
                }
                if !crate::for_each_model_provider_slot!(unchanged) {
                    return Err(ModelEditError::ProviderSettingsDrift);
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| ModelEditError::CheckInputs)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: &str = r#"schema_version = 4
[providers.models.custom.a]
model = "enc:literal-model-name"
uri = "http://127.0.0.1:9001"
[providers.models.custom.b]
model = "test-model"
uri = "http://127.0.0.1:9002"
[agents.research]
model_provider = "custom.a"
[agents.support]
model_provider = "custom.a"
"#;

    fn committed(folder: &tempfile::TempDir, input: &str) -> Config {
        let path = folder.path().join("config.toml");
        std::fs::write(&path, input).unwrap();
        let mut cfg = crate::migration::migrate_to_current(input).unwrap();
        cfg.config_path = path.clone();
        cfg.loaded_from = Some(path);
        cfg
    }

    #[tokio::test]
    async fn guard_distinguishes_drift_from_an_unrelated_agent_edit() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = committed(&dir, INPUT);
        let changed = INPUT.replace(
            "[agents.support]\nmodel_provider = \"custom.a\"",
            "[agents.support]\nmodel_provider = \"custom.b\"",
        );
        std::fs::write(&cfg.config_path, &changed).unwrap();
        cfg.check_model_edit_base("research", "custom.b")
            .await
            .unwrap();
        assert!(
            cfg.check_model_edit_base("support", "custom.b")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), changed);
        let moved = INPUT.replace("9002", "9003");
        std::fs::write(&cfg.config_path, &moved).unwrap();
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        assert!(
            cfg.check_model_edit_base("research", "custom.b")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), moved);
    }

    #[tokio::test]
    async fn guard_refuses_a_changed_fallback_behind_the_requested_profile() {
        let dir = tempfile::tempdir().unwrap();
        let input = INPUT.replace(
            "[providers.models.custom.a]",
            "[providers.models.custom.a]\nfallback = [\"custom.b\"]",
        );
        let cfg = committed(&dir, &input);
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        std::fs::write(&cfg.config_path, input.replace("9002", "9012")).unwrap();
        assert!(
            cfg.check_model_edit_base("research", "custom.a")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn guard_compares_encrypted_headers_and_routes_without_external_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path(), true);
        let protected = store.encrypt("fixture").unwrap();
        let input = format!(
            r#"{INPUT}
[providers.models.custom.a.extra_headers]
X-Test = "{protected}"
[[model_routes]]
hint = "quick"
model_provider = "custom.b"
model = "test-model"
api_key = "{protected}"
"#
        );
        let mut cfg = committed(&dir, &input);
        cfg.providers
            .models
            .custom
            .get_mut("a")
            .unwrap()
            .base
            .extra_headers
            .insert("X-Test".into(), "fixture".into());
        cfg.model_routes[0].api_key = Some("fixture".into());
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        cfg.model_routes[0].api_key = Some("different".into());
        assert!(
            cfg.check_model_edit_base("research", "custom.b")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn guard_compares_family_credentials_after_normal_decryption() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path(), true);
        for (family, field) in [
            ("qwen", "oauth_refresh_token"),
            ("minimax", "oauth_refresh_token"),
            ("gemini", "oauth_client_id"),
            ("gemini", "oauth_client_secret"),
            ("openrouter", "management_api_key"),
        ] {
            let target = format!("{family}.selected");
            let input = |secret: &str| {
                let encrypted = store.encrypt(secret).unwrap();
                format!(
                    "{INPUT}\n[secrets]\nencrypt = true\n[providers.models.{target}]\nmodel = \"demo\"\n{field} = \"{encrypted}\"\n"
                )
            };
            let mut cfg = committed(&dir, &input("original-fixture"));
            cfg.decrypt_secrets(&store).unwrap();
            // Saving the same value with a new nonce is not credential drift.
            std::fs::write(&cfg.config_path, input("original-fixture")).unwrap();
            cfg.check_model_edit_base("research", &target)
                .await
                .unwrap();

            let changed = input("updated-fixture");
            std::fs::write(&cfg.config_path, &changed).unwrap();
            let err = cfg
                .check_model_edit_base("research", &target)
                .await
                .unwrap_err();
            assert_eq!(err, ModelEditError::ProviderSettingsDrift);
            assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), changed);
        }
    }

    #[tokio::test]
    async fn guard_never_echoes_invalid_config_or_override_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = committed(&dir, INPUT);
        std::fs::write(&cfg.config_path, "api_key = \"broken-fixture").unwrap();
        let err = cfg
            .check_model_edit_base("research", "custom.b")
            .await
            .unwrap_err();
        assert_eq!(err, ModelEditError::ParseDisk);

        std::fs::write(&cfg.config_path, INPUT).unwrap();
        cfg.pre_override_snapshots.insert(
            "providers.models.custom.b.max_tokens".into(),
            "bad-override-fixture".into(),
        );
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        let err = cfg
            .check_model_edit_base("research", "custom.b")
            .await
            .unwrap_err();
        assert_eq!(err, ModelEditError::RestoreSettings);
    }

    #[tokio::test]
    async fn guard_compares_encrypted_credentials_through_multiple_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path(), true);
        let input = INPUT
            .replace("9001\"", "9001\"\nfallback = [\"custom.b\"]")
            .replace("9002\"", "9002\"\nfallback = [\"qwen.secondary\"]");
        let token = store.encrypt("original-fixture").unwrap();
        let input = format!(
            "{input}\n[providers.models.qwen.secondary]\nmodel = \"demo\"\noauth_refresh_token = \"{token}\"\n"
        );
        let mut cfg = committed(&dir, &input);
        cfg.decrypt_secrets(&store).unwrap();
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        let changed = input.replace(&token, &store.encrypt("updated-fixture").unwrap());
        std::fs::write(&cfg.config_path, changed).unwrap();
        assert!(
            cfg.check_model_edit_base("research", "custom.a")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn guard_leaves_external_credentials_literal_and_only_decrypts_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let input = format!(
            r#"{INPUT}
[providers.models.qwen.selected]
model = "demo"
oauth_refresh_token = "op://test/fixture/reference"
[providers.models.gemini.other]
model = "demo"
oauth_client_secret = "enc2:invalid-fixture"
"#
        );
        let mut cfg = committed(&dir, &input);
        let key = "providers.models.qwen.selected.oauth_refresh_token";
        cfg.onepassword_reference_snapshots
            .insert(key.into(), "op://test/fixture/reference".into());
        cfg.set_prop(key, "resolved-fixture").unwrap();
        cfg.check_model_edit_base("research", "qwen.selected")
            .await
            .unwrap();
        let err = cfg
            .check_model_edit_base("research", "gemini.other")
            .await
            .unwrap_err();
        assert_eq!(err, ModelEditError::ProviderCredentials);
        assert!(!dir.path().join(".secret_key").exists());
        std::fs::write(
            &cfg.config_path,
            input.replace("fixture/reference", "fixture/other"),
        )
        .unwrap();
        assert!(
            cfg.check_model_edit_base("research", "qwen.selected")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn guard_checks_original_references_and_rejects_environment_owned_agent() {
        let dir = tempfile::tempdir().unwrap();
        let input = INPUT.replace(
            "model = \"test-model\"",
            "model = \"test-model\"\napi_key = \"op://test/fixture/key\"",
        );
        let mut cfg = committed(&dir, &input);
        let key = "providers.models.custom.b.api_key";
        cfg.onepassword_reference_snapshots
            .insert(key.into(), "op://test/fixture/key".into());
        cfg.pre_override_snapshots
            .insert(key.into(), "before-injection".into());
        cfg.set_prop(key, "injected").unwrap();
        cfg.check_model_edit_base("research", "custom.b")
            .await
            .unwrap();
        cfg.env_overridden_paths
            .insert("agents.research.model_provider".into());
        assert!(
            cfg.check_model_edit_base("research", "custom.b")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&cfg.config_path).unwrap(), input);
    }
}

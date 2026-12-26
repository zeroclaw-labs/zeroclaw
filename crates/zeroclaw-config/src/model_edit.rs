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
        let raw = match tokio::fs::read_to_string(&self.config_path).await {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.loaded_from.is_none() => {
                return Ok(());
            }
            Err(_) => return Err(ModelEditError::VerifyDisk),
        };
        let mut source = Box::new(self.clone());
        let (alias, target) = (alias.to_owned(), target.to_owned());
        tokio::task::spawn_blocking(move || {
            // Parse errors can quote the offending TOML line. The guard's
            // errors are returned to the caller through config/set.
            let disk = Box::new(
                crate::migration::migrate_to_current(&raw)
                    .map_err(|_| ModelEditError::ParseDisk)?,
            );
            if disk.agent(&alias).map(|a| &a.model_provider)
                != source.agent(&alias).map(|a| &a.model_provider)
            {
                return Err(ModelEditError::AgentSelectionDrift);
            }
            // Follow exact model references, including route targets and transitive
            // fallbacks. Unrelated connections must never trigger a credential read.
            let mut saved = disk
                .provider_registry_for_diagnostics()
                .map_err(|_| ModelEditError::ParseDisk)?;
            let mut pending = vec![crate::provider_registry::ModelRef::from(target.as_str())];
            pending.extend(
                disk.model_routes
                    .iter()
                    .map(|route| route.model_ref.as_str().into()),
            );
            let mut visited = std::collections::BTreeSet::new();
            let mut paths = std::collections::BTreeSet::new();
            let mut include = |section: &str, id: &str| {
                let id = id.replace('~', "~0").replace('/', "~1");
                paths.insert(format!("/providers/{section}/{id}"));
            };
            while let Some(key) = pending.pop() {
                if !visited.insert(key.clone()) {
                    continue;
                }
                let model = saved
                    .models
                    .get(&key)
                    .ok_or(ModelEditError::ProviderReferenceDrift)?;
                include("models", key.as_str());
                include("fallback", key.as_str());
                include("connections", model.provider().as_str());
                let connection = saved
                    .connections
                    .get(model.provider())
                    .ok_or(ModelEditError::MissingProviderProfile)?;
                if let Some((Some(preset), _)) = connection.chat_defaults() {
                    include("model_presets", preset.as_str());
                }
                if let crate::provider_registry::ModelDefinition::Chat(chat) = model
                    && let Some(preset) = &chat.preset
                {
                    include("model_presets", preset.as_str());
                }
                if let Some(next) = saved.fallback.get(&key) {
                    pending.extend(next.iter().cloned());
                }
            }
            // Unwind environment injection first, then restore op:// references.
            // Compare these references literally, without executing a subprocess.
            let mut overrides = std::mem::take(&mut source.pre_override_snapshots);
            let mut external = std::mem::take(&mut source.onepassword_reference_snapshots);
            let relevant = |path: &str| {
                path == "model_routes"
                    || path.starts_with("model_routes.")
                    || paths.iter().any(|prefix| {
                        path.strip_prefix(prefix.as_str())
                            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
                    })
            };
            overrides.retain(|path, _| relevant(path));
            external.retain(|path, _| relevant(path));
            crate::env_overrides::mask_env_overrides_for_save(&mut source, &overrides)
                .map_err(|_| ModelEditError::RestoreSettings)?;
            crate::schema::restore_onepassword_references_for_save(
                &mut source,
                &external,
                &Default::default(),
            )
            .map_err(|_| ModelEditError::RestoreSettings)?;
            let root = source
                .config_path
                .parent()
                .ok_or(ModelEditError::MissingConfigDir)?;
            let store = SecretStore::for_local_comparison(root, disk.secrets.encrypt);
            if serde_json::to_value(&disk.model_routes)
                .map_err(|_| ModelEditError::CompareSettings)?
                != serde_json::to_value(&source.model_routes)
                    .map_err(|_| ModelEditError::CompareSettings)?
            {
                return Err(ModelEditError::RoutesDrift);
            }
            let current = source
                .provider_registry_for_diagnostics()
                .map_err(|_| ModelEditError::CompareSettings)?;
            let mut decrypted = std::collections::BTreeSet::new();
            for key in visited {
                let route_only = key.as_str() != target
                    && disk
                        .model_routes
                        .iter()
                        .any(|route| route.model_ref.as_str() == key.as_str());
                let (Some(model), Some(expected)) =
                    (saved.models.get(&key), current.models.get(&key))
                else {
                    return Err(ModelEditError::ProviderReferenceDrift);
                };
                let provider = model.provider();
                let connection = saved
                    .connections
                    .get_mut(provider)
                    .ok_or(ModelEditError::MissingProviderProfile)?;
                if decrypted.insert(provider.clone()) {
                    connection
                        .decrypt_secrets(&store, "providers.connections")
                        .map_err(|_| {
                            if route_only {
                                ModelEditError::RouteCredentials
                            } else {
                                ModelEditError::ProviderCredentials
                            }
                        })?;
                }
                let preset = match model {
                    crate::provider_registry::ModelDefinition::Chat(chat) => chat.preset.as_ref(),
                    _ => None,
                };
                let defaults = connection.chat_defaults().and_then(|(preset, _)| preset);
                let left = (
                    model,
                    Some(&*connection),
                    saved.fallback.get(&key),
                    preset.and_then(|p| saved.model_presets.get(p)),
                    defaults.and_then(|p| saved.model_presets.get(p)),
                );
                let right = (
                    expected,
                    current.connections.get(provider),
                    current.fallback.get(&key),
                    preset.and_then(|p| current.model_presets.get(p)),
                    defaults.and_then(|p| current.model_presets.get(p)),
                );
                if serde_json::to_value(left).map_err(|_| ModelEditError::CompareSettings)?
                    != serde_json::to_value(right).map_err(|_| ModelEditError::CompareSettings)?
                {
                    return Err(if route_only {
                        ModelEditError::RoutesDrift
                    } else {
                        ModelEditError::ProviderSettingsDrift
                    });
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
        // Use explicit V5 settings so changing the selected agent cannot
        // implicitly change a model's migrated tool-call policy.
        let input = r#"schema_version = 5
[providers.connections.a]
kind = "custom"
uri = "http://127.0.0.1:9001"
[providers.connections.b]
kind = "custom"
uri = "http://127.0.0.1:9002"
[providers.models."custom.a"]
capability = "chat"
provider = "a"
model = "enc:literal-model-name"
[providers.models."custom.b"]
capability = "chat"
provider = "b"
model = "test-model"
[agents.research]
model_provider = "custom.a"
[agents.support]
model_provider = "custom.a"
"#;
        let cfg = committed(&dir, input);
        let changed = input.replace(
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
        let moved = input.replace("9002", "9003");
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
        cfg.decrypt_secrets(&store).unwrap();
        cfg.check_model_edit_base("research", "custom.a")
            .await
            .unwrap();
        cfg.model_routes[0].model_ref = "custom.a".into();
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
            let auth = if family == "minimax" {
                "auth_mode = \"o_auth\"\n"
            } else {
                ""
            };
            let input = |secret: &str| {
                let encrypted = store.encrypt(secret).unwrap();
                format!(
                    "{INPUT}\n[secrets]\nencrypt = true\n[providers.models.{target}]\nmodel = \"demo\"\n{auth}{field} = \"{encrypted}\"\n"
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
            "/providers/models/custom.b/options/max_tokens".into(),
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
        let key = "/providers/connections/legacy.qwen.selected/auth/refresh_token";
        cfg.onepassword_reference_snapshots =
            crate::schema::collect_onepassword_reference_snapshots(&cfg).unwrap();
        assert!(cfg.onepassword_reference_snapshots.contains_key(key));
        crate::provider_registry::env_input::set(&mut cfg, key, "resolved-fixture", false).unwrap();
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
        let key = "/providers/connections/legacy.custom.b/auth/api_key";
        cfg.onepassword_reference_snapshots =
            crate::schema::collect_onepassword_reference_snapshots(&cfg).unwrap();
        assert!(cfg.onepassword_reference_snapshots.contains_key(key));
        crate::provider_registry::env_input::set(&mut cfg, key, "resolved-fixture", false).unwrap();
        let before = crate::provider_registry::env_input::snapshot(&cfg, key).unwrap();
        cfg.pre_override_snapshots.insert(key.into(), before);
        crate::provider_registry::env_input::set(&mut cfg, key, "injected", false).unwrap();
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

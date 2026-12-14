//! Compare the inputs of a supervised model edit with the original installation.
//! A normal dirty write preserves unrelated changes. A changed endpoint or
//! selector, though, would give the next turn different behavior after restart.
use crate::schema::Config;
use crate::secrets::SecretStore;
use anyhow::{Context, Result, ensure};

impl Config {
    /// Check the persisted inputs to one direct agent selection, under the
    /// existing config writer. Do not resolve external credentials on read.
    pub async fn check_model_edit_base(&self, alias: &str, target: &str) -> Result<()> {
        ensure!(
            !self.prop_is_env_overridden(&format!("agents.{alias}.model_provider")),
            "cannot change a model selection owned by the environment"
        );
        self.check_model_inputs(Some(alias), target).await
    }

    /// Verify the original profile (including its route and fallback inputs)
    /// before preparing an in-place edit through the supervised writer.
    pub async fn check_profile_edit_base(&self, path: &str, target: &str) -> Result<()> {
        ensure!(
            !self.prop_is_env_overridden(path),
            "cannot change a provider setting owned by the environment"
        );
        self.check_model_inputs(None, target).await
    }

    async fn check_model_inputs(&self, alias: Option<&str>, target: &str) -> Result<()> {
        let raw = match tokio::fs::read_to_string(&self.config_path).await {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.loaded_from.is_none() => {
                return Ok(());
            }
            Err(e) => return Err(e).context("cannot verify current model settings on disk"),
        };
        let mut source = Box::new(self.clone());
        let (alias, target) = (alias.map(str::to_owned), target.to_owned());
        tokio::task::spawn_blocking(move || {
            let mut disk = Box::new(crate::migration::migrate_to_current(&raw)?);
            if let Some(alias) = alias {
                ensure!(
                    disk.agent(&alias).map(|a| &a.model_provider)
                        == source.agent(&alias).map(|a| &a.model_provider),
                    "agent selection changed on disk, reload before editing"
                );
            }
            // Unwind environment injection first, then restore op:// references.
            // Compare these references literally, without executing a subprocess.
            let overrides = std::mem::take(&mut source.pre_override_snapshots);
            let external = std::mem::take(&mut source.onepassword_reference_snapshots);
            for (path, original) in overrides.into_iter().chain(external) {
                if path.starts_with("providers.models.") || path.starts_with("model_routes.") {
                    source.set_prop(&path, &original)?;
                }
            }
            let root = source.config_path.parent().context("missing config directory")?;
            let store = SecretStore::new(root, disk.secrets.encrypt);
            let decode = |text: &mut String| -> Result<()> {
                if SecretStore::is_encrypted(text) && !SecretStore::is_onepassword_ref(text) {
                    *text = store.decrypt(text)?;
                }
                Ok(())
            };
            let mut pending = vec![target];
            for route in &mut disk.model_routes {
                if let Some(value) = &mut route.api_key {
                    decode(value)?;
                }
                pending.push(route.model_provider.clone());
            }
            ensure!(serde_json::to_value(&disk.model_routes)? == serde_json::to_value(&source.model_routes)?,
                "model routes changed on disk, reload before editing");
            // Route construction also uses the target's transitive fallbacks.
            // Ignore unrelated profiles, even when they have changed on disk.
            let mut visited = std::collections::HashSet::new();
            let saved = &mut disk.providers.models;
            while let Some(key) = pending.pop() {
                let resolve = |c: &crate::providers::ModelProviders| {
                    c.find_by_name(key.trim()).map(|(family, name, _)| (family, name))
                };
                let resolved = resolve(saved);
                ensure!(resolved == resolve(&source.providers.models),
                    "provider reference changed on disk, reload before editing");
                let Some((family, name)) = resolved else {continue};
                if !visited.insert((family, name.clone())) {continue}
                let profile = saved.ensure(family, &name).context("missing provider profile")?;
                for value in profile.api_key.iter_mut().chain(profile.extra_headers.values_mut()) {
                    decode(value)?;
                }
                pending.extend(profile.fallback.iter().map(ToString::to_string));
                if family == "openrouter"
                    && let Some(value) = saved.openrouter.get_mut(&name).and_then(|p| p.management_api_key.as_mut())
                {
                    decode(value)?;
                }
                macro_rules! unchanged {
                    ($(($field:ident, $kind:literal, $ty:ty)),+ $(,)?) => {
                        match family {
                            $($kind => serde_json::to_value(saved.$field.get(&name))?
                                == serde_json::to_value(source.providers.models.$field.get(&name))?,)+
                            _ => false,
                        }
                    };
                }
                ensure!(crate::for_each_model_provider_slot!(unchanged),
                    "provider settings changed on disk, reload before editing");
            }
            Ok(())
        }).await.context("checking model edit inputs")?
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

//! Post-turn memory consolidation for chat sessions.

use std::sync::Arc;

/// Build turn-end consolidation from the completed agent's admitted
/// configuration and active provider/model pair. A model switch can change
/// that pair without changing the agent's configured default. The active model
/// wins when non-empty; otherwise the selected entry's configured model is used.
/// Unresolved references skip consolidation rather than selecting another entry.
pub async fn build_consolidation_model(
    config: Arc<zeroclaw_config::schema::Config>,
    agent_alias: &str,
    provider_ref: &str,
    model: &str,
) -> Option<(
    Box<dyn zeroclaw_api::model_provider::ModelProvider>,
    String,
    zeroclaw_api::model_provider::CallSampling,
)> {
    if !config.is_configured_model_ref(provider_ref) {
        return None;
    }
    let sampling = zeroclaw_providers::temperature::Temperature::default()
        .for_call(Some(Arc::clone(&config)), provider_ref);
    let runtime = zeroclaw_providers::model::build_model_nonblocking(
        config,
        agent_alias,
        provider_ref,
        Some(model),
    )
    .await
    .ok()?;
    let (provider, identity, _) = runtime.into_parts();
    Some((provider, identity.model_id, sampling))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn build_consolidation_model_skips_missing_or_invalid_provider_refs() {
        let config = Arc::new(zeroclaw_config::schema::Config::default());
        for model_ref in ["not-configured", "ollama.missing"] {
            assert!(
                build_consolidation_model(config.clone(), "worker", model_ref, "m")
                    .await
                    .is_none()
            );
        }
    }
}

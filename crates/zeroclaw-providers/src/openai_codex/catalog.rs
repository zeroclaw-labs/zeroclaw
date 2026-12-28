use crate::openai_reasoning::NativeEffort;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const CATALOG_URL: &str = "https://chatgpt.com/backend-api/codex/models";
const CLIENT_VERSION: &str = "0.177.4";
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;

type ModelEfforts = HashMap<String, Vec<NativeEffort>>;

#[derive(Clone, Default)]
pub(super) struct ReasoningCatalog {
    cache: Arc<Mutex<Option<CachedCatalog>>>,
    #[cfg(test)]
    pub(super) test_url: Option<String>,
}

struct CachedCatalog {
    account_id: String,
    credential_fingerprint: [u8; 32],
    expires_at: Instant,
    efforts: ModelEfforts,
}

impl ReasoningCatalog {
    pub(super) async fn efforts(
        &self,
        model: &str,
        account_id: &str,
        token: &str,
    ) -> Option<Vec<NativeEffort>> {
        // Share one bounded refresh between concurrent turns on this provider.
        let fingerprint: [u8; 32] = Sha256::digest(token).into();
        let mut cache = self.cache.lock().await;
        if let Some(cached) = cache.as_ref().filter(|cached| {
            cached.account_id == account_id
                && cached.credential_fingerprint == fingerprint
                && cached.expires_at > Instant::now()
        }) {
            return cached.efforts.get(model).cloned();
        }
        let url = CATALOG_URL;
        #[cfg(test)]
        let url = self.test_url.as_deref().unwrap_or(url);
        let (efforts, ttl) = match fetch_catalog(url, account_id, token).await {
            Ok(efforts) => (efforts, Duration::from_secs(900)),
            Err(reason) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(serde_json::json!({"reason": reason})),
                    "OpenAI Codex reasoning catalog unavailable"
                );
                (HashMap::new(), Duration::from_secs(60))
            }
        };
        let selected = efforts.get(model).cloned();
        *cache = Some(CachedCatalog {
            account_id: account_id.to_owned(),
            credential_fingerprint: fingerprint,
            expires_at: Instant::now() + ttl,
            efforts,
        });
        selected
    }
}

async fn fetch_catalog(
    url: &str,
    account_id: &str,
    token: &str,
) -> Result<ModelEfforts, &'static str> {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(3));
    let client = zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(
        builder,
        "model_provider.openai",
    )
    .and_then(|builder| builder.build().map_err(anyhow::Error::from))
    .map_err(|_| "client_setup")?;
    let mut response = client
        .get(url)
        .query(&[("client_version", CLIENT_VERSION)])
        .bearer_auth(token)
        .header("chatgpt-account-id", account_id)
        .header("originator", "pi")
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                "timeout"
            } else {
                "transport"
            }
        })?;
    if !response.status().is_success() {
        return Err(
            if response.status().as_u16() == 401 || response.status().as_u16() == 403 {
                "authorization"
            } else {
                "http_status"
            },
        );
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if err.is_timeout() {
            "timeout"
        } else {
            "body_read"
        }
    })? {
        if chunk.len() > MAX_CATALOG_BYTES - body.len() {
            return Err("body_size");
        }
        body.extend_from_slice(&chunk);
    }
    decode_catalog(&body).map_err(|_| "invalid_catalog")
}

fn decode_catalog(body: &[u8]) -> anyhow::Result<ModelEfforts> {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<Model>,
    }

    #[derive(Deserialize)]
    struct Model {
        slug: String,
        supported_reasoning_levels: Vec<Level>,
    }

    #[derive(Deserialize)]
    struct Level {
        effort: String,
    }

    let catalog: Catalog = serde_json::from_slice(body)?;
    let mut models = HashMap::new();
    for model in catalog.models {
        let mut efforts: Vec<_> = model
            .supported_reasoning_levels
            .iter()
            .filter_map(|level| NativeEffort::from_catalog(&level.effort))
            .collect();
        efforts.sort_unstable();
        efforts.dedup();
        anyhow::ensure!(
            models.insert(model.slug, efforts).is_none(),
            "duplicate model in Codex catalog"
        );
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_new_model_ids_and_only_fixed_efforts() {
        let models = decode_catalog(
            br#"{
            "models": [
                {"slug":"future-model","supported_reasoning_levels":[
                    {"effort":"max"},{"effort":"ultra"},{"effort":"low"},
                    {"effort":"persistent"},{"effort":"low"},{"effort":"future-mode"}
                ]},
                {"slug":"plain-model","supported_reasoning_levels":[]}
            ]
        }"#,
        )
        .unwrap();
        assert_eq!(
            models["future-model"],
            [NativeEffort::Low, NativeEffort::Max]
        );
        assert!(models["plain-model"].is_empty());
        assert!(!models.contains_key("missing-model"));
    }

    #[test]
    fn omitted_capabilities_are_invalid() {
        assert!(decode_catalog(br#"{"models":[{"slug":"gpt-6.3-astra"}]}"#).is_err());
    }

    #[test]
    fn rejects_duplicate_model_metadata() {
        assert!(
            decode_catalog(
                br#"{"models":[
            {"slug":"a","supported_reasoning_levels":[]},
            {"slug":"a","supported_reasoning_levels":[]}
        ]}"#
            )
            .is_err()
        );
    }
}

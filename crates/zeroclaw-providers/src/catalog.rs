//! Per-family catalog source table.

use std::time::Duration;

use anyhow::Result;
use serde::Deserialize;

use crate::compatible::{MAX_MODELS_RESPONSE_BYTES, read_body_capped};

const NEARAI_CATALOG_URL: &str = "https://cloud-api.near.ai/v1/model/list";
const ATLASCLOUD_CATALOG_URL: &str = "https://api.atlascloud.ai/v1/models";
const OBSCURIFY_CATALOG_URL: &str = "https://obscurify.ai/v1/models";
const INFERENCE_NET_CATALOG_URL: &str = "https://api.inference.net/v1/models";
const AIMLAPI_CATALOG_URL: &str = "https://api.aimlapi.com/v1/models";
/// Catalog `type` of models served through `POST /v1/chat/completions`.
pub(crate) const AIMLAPI_CHAT_MODEL_TYPE: &str = "openai/chat-completions";
const FETCH_TIMEOUT_SECS: u64 = 10;
const MINIMAX_TEXT_MODELS: [&str; 2] = ["MiniMax-M3.1-Flash", "MiniMax-M3"];

/// `(models.dev key, openrouter.ai vendor prefix)` for a family name.
/// Either or both can be `None` for families with no public catalog
/// (local-only servers, credential-required APIs without a public
/// `/models` index).
#[must_use]
pub fn catalog_source_for(family: &str) -> Option<(Option<&'static str>, Option<&'static str>)> {
    let pair: (Option<&'static str>, Option<&'static str>) = match family {
        // First-party / bespoke factories.
        "openai" => (Some("openai"), Some("openai")),
        "anthropic" => (Some("anthropic"), Some("anthropic")),
        "azure" => (Some("azure"), None),
        "bedrock" => (Some("amazon-bedrock"), None),
        "gemini" => (Some("google"), Some("google")),
        "grok_cli" => (Some("xai"), Some("x-ai")),
        "antigravity_cli" => (Some("google"), Some("google")),
        "openrouter" => (Some("openrouter"), Some("openrouter")),
        "copilot" => (Some("github-copilot"), None),
        "minimax" => (Some("minimax"), Some("minimax")),
        "lmstudio" => (Some("lmstudio"), None),
        "kilocli" => (Some("kilo"), None),
        "kilo" => (Some("kilo"), None),
        // Self-hosted gateway: prices come live from its own /v1/models
        // (PUBLIC_MODEL_LISTING), never from models.dev or OpenRouter.
        "zerorouter" => (None, None),
        "ovh" => (Some("ovhcloud"), None),
        // Compat families — mirrors the consts in CompatFamilySpec impls.
        "moonshot" => (Some("moonshotai"), Some("moonshotai")),
        "qwen" => (Some("alibaba"), Some("qwen")),
        "glm" => (Some("zhipuai"), None),
        "zai" => (Some("zai"), Some("z-ai")),
        "doubao" => (None, Some("bytedance")),
        "hunyuan" => (None, Some("tencent")),
        "qianfan" => (None, Some("baidu")),
        "groq" => (Some("groq"), None),
        "mistral" => (Some("mistral"), Some("mistralai")),
        "deepseek" => (Some("deepseek"), Some("deepseek")),
        "together" => (Some("togetherai"), None),
        "fireworks" => (Some("fireworks-ai"), None),
        "cohere" => (Some("cohere"), Some("cohere")),
        "perplexity" => (Some("perplexity"), Some("perplexity")),
        "xai" => (Some("xai"), Some("x-ai")),
        "cerebras" => (Some("cerebras"), None),
        "deepinfra" => (Some("deepinfra"), None),
        "huggingface" => (Some("huggingface"), None),
        "ai21" => (None, Some("ai21")),
        "reka" => (None, Some("rekaai")),
        "baseten" => (Some("baseten"), None),
        "nebius" => (Some("nebius"), None),
        "friendli" => (Some("friendli"), None),
        "stepfun" => (Some("stepfun"), Some("stepfun")),
        "aihubmix" => (Some("aihubmix"), None),
        "siliconflow" => (Some("siliconflow"), None),
        "venice" => (Some("venice"), None),
        // NEAR AI Cloud publishes its own no-auth catalog at /v1/model/list.
        // `list_models_for_family` handles that path before using this tuple.
        "nearai" => (None, None),
        "novita" => (Some("novita-ai"), None),
        "nvidia" => (Some("nvidia"), Some("nvidia")),
        "vercel" => (Some("vercel"), None),
        "cloudflare" => (Some("cloudflare-ai-gateway"), None),
        "opper" => (Some("opper"), None),
        "standardcompute" => (Some("standardcompute"), None),
        // These families publish their own OpenAI-compatible model catalogs.
        "atlascloud" | "lowrefusal" => (None, None),
        // Obscurify.ai also serves a no-auth OpenAI-compatible `/models`
        // endpoint, handled in `list_models_for_family` like Atlas Cloud.
        "obscurify" => (None, None),
        // TrustedRouter exposes a no-auth OpenAI-compatible `/v1/models` endpoint
        // (`PUBLIC_MODEL_LISTING`); live listing and pricing come directly from it,
        // never from models.dev or OpenRouter.
        "trustedrouter" => (None, None),
        // Inference.net serves a no-auth OpenAI-compatible `/models`
        // endpoint, handled in `list_models_for_family`.
        "inference_net" => (None, None),
        // Sidehop serves a no-auth OpenAI-compatible `/models`
        // endpoint, handled in `list_models_for_family`.
        "sidehop" => (None, None),
        // LLMTR's public `/v1/models` is read by the constructed provider
        // (`PUBLIC_MODEL_LISTING`). No models.dev or OpenRouter fallback, and
        // no second live fetch in this table.
        "llmtr" => (None, None),
        // MartLLM serves a no-auth OpenAI-compatible `/models` endpoint,
        // handled in `list_models_for_family`.
        "martllm" => (None, None),
        // AtmoRouter serves a no-auth OpenAI-compatible `/models` endpoint,
        // handled in `list_models_for_family`.
        "atmorouter" => (None, None),
        // AIGROW serves a no-auth OpenAI-compatible `/models` endpoint,
        // handled in `list_models_for_family`.
        "aigrow" => (None, None),
        // CommentLLM also serves a no-auth OpenAI-compatible `/models`
        // endpoint, handled in `list_models_for_family`.
        "commentllm" => (None, None),
        // DropRouter also serves a no-auth OpenAI-compatible `/models`
        // endpoint, handled in `list_models_for_family`.
        "droprouter" => (None, None),
        // Guts Verse also serves a no-auth OpenAI-compatible `/models`
        // endpoint, handled in `list_models_for_family`.
        "gutsverse" => (None, None),
        // Synap serves a no-auth OpenAI-compatible `/models` endpoint,
        // handled in `list_models_for_family`.
        "synap402" => (None, None),
        // AI/ML API serves a no-auth `/models` index covering chat, image,
        // video and audio models; only the chat ones are listed.
        "aimlapi" => (None, None),
        "synthetic" => (Some("synthetic"), None),
        "opencode" => (Some("opencode"), None),
        "atomic_chat" => (Some("atomic-chat"), None),
        "telnyx" => (None, None),
        "crusoe" => (None, None),
        // Families with no public catalog: local-only servers (no public
        // /models index without a running server) or credential-required
        // APIs with no published catalog. Operator pastes a credential and
        // the provider's `/models` endpoint serves the list directly.
        "sambanova" | "hyperbolic" | "anyscale" | "nscale" | "lepton" | "yi" | "baichuan"
        | "oaklm" | "avian" | "deepmyst" | "astrai" | "sglang" | "vllm" | "osaurus" | "litellm"
        | "llamacpp" | "ollama" | "hailo_ollama" | "manifest" | "morph" | "github_models"
        | "upstage" | "featherless" | "arcee" | "lambda_ai" | "inception" | "cheaperinference"
        | "bf16" | "hopscotch" | "gmicloud" | "aiapi_network" | "anubisrouter" | "custom" => {
            (None, None)
        }
        _ => return None,
    };
    Some(pair)
}

#[derive(Debug, Deserialize)]
struct NearaiCatalog {
    #[serde(default)]
    models: Vec<NearaiModel>,
}

#[derive(Debug, Deserialize)]
struct NearaiModel {
    #[serde(rename = "modelId")]
    model_id: String,
    #[serde(default)]
    metadata: NearaiModelMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct NearaiModelMetadata {
    #[serde(default)]
    architecture: NearaiArchitecture,
}

#[derive(Debug, Default, Deserialize)]
struct NearaiArchitecture {
    #[serde(default, rename = "outputModalities")]
    output_modalities: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiModelsCatalog {
    #[serde(default)]
    data: Vec<OpenAiModelEntry>,
}

#[derive(Debug, Deserialize)]
struct OpenAiModelEntry {
    id: String,
}

pub(crate) fn parse_openai_models_catalog(bytes: &[u8]) -> Result<Vec<String>> {
    let catalog: OpenAiModelsCatalog = serde_json::from_slice(bytes)?;
    let mut ids: Vec<String> = catalog
        .data
        .into_iter()
        .map(|model| model.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

#[derive(Debug, Deserialize)]
struct AimlapiModelsCatalog {
    #[serde(default)]
    data: Vec<AimlapiModelEntry>,
}

#[derive(Debug, Deserialize)]
struct AimlapiModelEntry {
    id: String,
    #[serde(default, rename = "type")]
    model_type: Option<String>,
}

/// Parse the AI/ML API `/v1/models` index, keeping only chat-completions
/// models. The same index lists image, video, audio and embedding models,
/// which the chat path cannot call.
pub(crate) fn parse_aimlapi_catalog(bytes: &[u8]) -> Result<Vec<String>> {
    let catalog: AimlapiModelsCatalog = serde_json::from_slice(bytes)?;
    let mut ids: Vec<String> = catalog
        .data
        .into_iter()
        .filter(|model| model.model_type.as_deref() == Some(AIMLAPI_CHAT_MODEL_TYPE))
        .map(|model| model.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

async fn list_aimlapi_models() -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
        .build()?;
    let response = client
        .get(AIMLAPI_CATALOG_URL)
        .send()
        .await?
        .error_for_status()?;
    let bytes = read_body_capped(response, MAX_MODELS_RESPONSE_BYTES).await?;
    parse_aimlapi_catalog(&bytes)
}

fn is_nearai_chat_model(model: &NearaiModel) -> bool {
    // Brittle: relies on NEAR keeping the "privacy-filter" substring in
    // audit-class model IDs. Revisit if NEAR exposes an architectural
    // classifier (e.g. a `model_class` or `endpoint_type` field) in the
    // catalog metadata.
    if model.model_id.contains("privacy-filter") {
        return false;
    }

    let arch = &model.metadata.architecture;
    arch.output_modalities
        .iter()
        .any(|modality| modality == "text")
}

pub(crate) fn parse_nearai_catalog(bytes: &[u8]) -> Result<Vec<String>> {
    let catalog: NearaiCatalog = serde_json::from_slice(bytes)?;
    let mut ids: Vec<String> = catalog
        .models
        .iter()
        .filter(|model| is_nearai_chat_model(model))
        .map(|model| model.model_id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

async fn list_nearai_models() -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
        .build()?;
    let response = client
        .get(NEARAI_CATALOG_URL)
        .send()
        .await?
        .error_for_status()?;
    let bytes = response.bytes().await?;
    parse_nearai_catalog(&bytes)
}

async fn list_public_openai_models(url: &str) -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
        .build()?;
    let response = client.get(url).send().await?.error_for_status()?;
    let bytes = read_body_capped(response, MAX_MODELS_RESPONSE_BYTES).await?;
    parse_openai_models_catalog(&bytes)
}

/// Probe the catalog for `family` without constructing a live provider.
/// Returns direct MiniMax defaults or the first available public catalog.
/// Errors if `family` is unknown or has no catalog source set.
pub async fn list_models_for_family(family: &str) -> Result<Vec<String>> {
    if family == "minimax" {
        // Direct API IDs come from MiniMax, not a gateway's route catalog.
        return Ok(MINIMAX_TEXT_MODELS
            .into_iter()
            .map(str::to_string)
            .collect());
    }
    if family == "nearai" {
        return list_nearai_models().await;
    }
    if family == "atlascloud" {
        return list_public_openai_models(ATLASCLOUD_CATALOG_URL).await;
    }
    if family == "obscurify" {
        return list_public_openai_models(OBSCURIFY_CATALOG_URL).await;
    }
    if family == "inference_net" {
        return list_public_openai_models(INFERENCE_NET_CATALOG_URL).await;
    }
    if family == "sidehop" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::SidehopEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "martllm" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::MartllmEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "atmorouter" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::AtmorouterEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "aigrow" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::AigrowEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }

    if family == "commentllm" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::CommentLlmEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "droprouter" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::DropRouterEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "gutsverse" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::GutsverseEndpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "synap402" {
        let url = format!(
            "{}/models",
            zeroclaw_config::schema::Synap402Endpoint::DEFAULT_URI
        );
        return list_public_openai_models(&url).await;
    }
    if family == "aimlapi" {
        return list_aimlapi_models().await;
    }

    if family == "lowrefusal" {
        let url = format!("{}/models", zeroclaw_config::schema::LOWREFUSAL_DEFAULT_URL);
        return list_public_openai_models(&url).await;
    }

    let Some((md_key, or_prefix)) = catalog_source_for(family) else {
        anyhow::bail!("unknown provider family {family:?}");
    };
    if let Some(k) = md_key
        && let Ok(ms) = crate::models_dev::list_models_for(k).await
        && !ms.is_empty()
    {
        return Ok(ms);
    }
    if let Some(p) = or_prefix {
        return crate::openrouter_catalog::list_models_for_vendor(p).await;
    }
    anyhow::bail!("no public catalog for family {family:?}")
}

fn minimax_text_slug(provider: &str, model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    let family = provider.split('.').next().unwrap_or(provider);
    let slug = if let Some(route) = lower.strip_prefix("minimax/") {
        route
    } else if let Some(route) = lower.strip_prefix("opencode/") {
        route
    } else if matches!(family, "minimax" | "opencode") {
        lower.as_str()
    } else {
        return None;
    };
    let numbered_family = ["minimax-m", "abab"].iter().any(|prefix| {
        slug.strip_prefix(prefix)
            .and_then(|suffix| suffix.as_bytes().first())
            .is_some_and(u8::is_ascii_digit)
    });
    (numbered_family
        || ["minimax-text", "minimax-vl", "minimax-01"]
            .iter()
            .any(|prefix| slug.starts_with(prefix)))
    .then(|| slug.to_string())
}

fn current_minimax_text_rank(provider: &str, model: &str) -> Option<usize> {
    let slug = minimax_text_slug(provider, model)?;
    let gateway = model.to_ascii_lowercase().starts_with("minimax/")
        || provider.split('.').next() == Some("opencode");
    let underlying = if gateway {
        slug.strip_suffix(":free")
            .or_else(|| slug.strip_suffix("-free"))
            .unwrap_or(&slug)
    } else {
        &slug
    };
    MINIMAX_TEXT_MODELS
        .iter()
        .position(|id| underlying.eq_ignore_ascii_case(id))
}

/// Prefer current MiniMax text choices without rewriting or removing returned IDs.
/// Bare IDs are interpreted only for MiniMax/OpenCode, preserving custom catalogs.
pub fn refresh_minimax_text_choices(provider: &str, models: &mut [String]) {
    models.sort_by_key(|model| current_minimax_text_rank(provider, model).unwrap_or(usize::MAX));
}

#[must_use]
pub fn sort_model_catalog_for_chat(provider: &str, models: Vec<String>) -> Option<Vec<String>> {
    let provider_l = provider.to_ascii_lowercase();
    let mut ranked: Vec<(i32, String, String)> = models
        .into_iter()
        .filter_map(|model| {
            let model_l = model.to_ascii_lowercase();
            if is_non_chat_model_lower(&model_l) {
                None
            } else {
                Some((chat_model_rank_lower(&provider_l, &model_l), model_l, model))
            }
        })
        .collect();
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut models: Vec<String> = ranked.into_iter().map(|(_, _, model)| model).collect();
    refresh_minimax_text_choices(provider, &mut models);
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

fn chat_model_rank_lower(provider: &str, model_l: &str) -> i32 {
    let mut rank = 100;

    if provider.starts_with("openai") {
        if model_l.starts_with("gpt-5") {
            rank -= 70;
        } else if model_l.starts_with("gpt-4.1")
            || model_l.starts_with("gpt-4o")
            || model_l.starts_with("o3")
            || model_l.starts_with("o4")
        {
            rank -= 55;
        } else if model_l.starts_with("gpt-3.5") {
            rank -= 10;
        }
    } else if contains_any(
        model_l,
        &[
            "claude", "sonnet", "opus", "gpt", "gemini", "deepseek", "qwen", "kimi", "llama",
            "mistral", "grok", "coder", "code", "reason", "r1", "o3", "o4",
        ],
    ) {
        rank -= 45;
    }

    rank
}

fn is_non_chat_model_lower(model: &str) -> bool {
    contains_any(
        model,
        &[
            "image",
            "audio",
            "tts",
            "transcribe",
            "embedding",
            "moderation",
            "realtime",
            "whisper",
        ],
    )
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Resolve a live or static model catalog while preserving configured-profile errors.
pub async fn model_catalog_with_config_result(
    config: Option<&zeroclaw_config::schema::Config>,
    model_provider: &str,
) -> anyhow::Result<(
    Vec<String>,
    Option<std::collections::HashMap<String, zeroclaw_api::model_provider::ModelPricing>>,
    bool,
)> {
    let resolved = config.and_then(|cfg| cfg.providers.models.find_by_name(model_provider));
    let api_key = resolved
        .as_ref()
        .and_then(|(_family, _alias, base)| base.api_key.clone());
    // Honor a configured custom endpoint so proxied / self-hosted OpenAI-compatible
    // deployments list from their own `/models` rather than the family default.
    let api_url = resolved.as_ref().and_then(|(_family, _alias, base)| {
        base.uri
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(ToString::to_string)
    });
    // `create_model_provider` and the chat-catalog ranker expect a bare family
    // name, not a dotted ref. Prefer the family `find_by_name` resolved; when it
    // could not (no config / unknown alias) strip any `<family>.<alias>` suffix
    // ourselves so a dotted selector still constructs.
    let family: &str = resolved
        .as_ref()
        .map(|(family, _alias, _base)| *family)
        .unwrap_or_else(|| {
            model_provider
                .split_once('.')
                .map_or(model_provider, |(f, _)| f)
        });

    let configured_profile = resolved.is_some();
    let has_dotted_profile_shape = model_provider
        .split_once('.')
        .is_some_and(|(family, _)| !family.contains(':'));
    if has_dotted_profile_shape && !configured_profile {
        anyhow::bail!(
            "configured provider profile `{model_provider}` does not exist; expected `<type>.<alias>` from providers.models"
        );
    }

    // A configured alias is the canonical source for provider construction:
    // it owns its endpoint, credential, headers, and typed runtime options.
    // Bare-family requests retain the public-catalog fallback below.
    let handle = match (config, resolved.as_ref()) {
        (Some(config), Some((resolved_family, resolved_alias, _))) => {
            let canonical_ref = format!("{resolved_family}.{resolved_alias}");
            crate::create_model_provider_from_ref(config, &canonical_ref)
        }
        _ => crate::create_model_provider_with_url(family, api_key.as_deref(), api_url.as_deref()),
    };

    let live_models = match handle {
        Ok(handle) => match crate::ProviderDispatch::from_ref(&*handle)
            .list_models_with_pricing()
            .await
        {
            Ok(models) => Some(models),
            Err(error) if configured_profile && model_listing_is_unsupported(&error) => None,
            Err(error) if configured_profile => {
                let error = crate::sanitize_api_error(&error.to_string());
                return Err(anyhow::Error::msg(format!(
                    "configured provider profile `{model_provider}` catalog failed: {error}"
                )));
            }
            Err(_) => None,
        },
        Err(error) if configured_profile => {
            let error = crate::sanitize_api_error(&error.to_string());
            return Err(anyhow::Error::msg(format!(
                "configured provider profile `{model_provider}` could not be constructed: {error}"
            )));
        }
        Err(_) => None,
    };

    if let Some(models) = live_models {
        if models.is_empty() && configured_profile {
            return Ok((Vec::new(), None, true));
        }
        if !models.is_empty() {
            let raw_pricing: std::collections::HashMap<
                String,
                zeroclaw_api::model_provider::ModelPricing,
            > = models
                .iter()
                .filter_map(|m| m.pricing.as_ref().map(|p| (m.id.clone(), p.clone())))
                .collect();
            let ids = models.into_iter().map(|m| m.id).collect();
            let Some(ids) = sort_model_catalog_for_chat(family, ids) else {
                return Ok((Vec::new(), None, false));
            };
            let pricing: std::collections::HashMap<
                String,
                zeroclaw_api::model_provider::ModelPricing,
            > = ids
                .iter()
                .filter_map(|id| raw_pricing.get(id).map(|p| (id.clone(), p.clone())))
                .collect();
            let pricing = if pricing.is_empty() {
                None
            } else {
                Some(pricing)
            };
            return Ok((ids, pricing, true));
        }
    }

    match list_models_for_family(family).await {
        Ok(models) if !models.is_empty() => Ok((
            sort_model_catalog_for_chat(family, models).unwrap_or_default(),
            None,
            true,
        )),
        _ => Ok((Vec::new(), None, false)),
    }
}

#[must_use]
pub fn model_listing_is_unsupported(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<zeroclaw_api::model_provider::ModelListingUnsupportedError>()
            .is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_canonical_family_has_a_catalog_table_entry() {
        macro_rules! collect_family_names {
            ($(($field:ident, $type_str:literal, $cfg_ty:ty)),+ $(,)?) => {
                vec![$($type_str),+]
            };
        }
        let families: Vec<&str> =
            zeroclaw_config::for_each_model_provider_slot!(collect_family_names);
        let mut missing: Vec<&str> = Vec::new();
        for family in &families {
            if crate::RETIRED_MODEL_PROVIDER_SLOTS.contains(family) {
                continue;
            }
            if catalog_source_for(family).is_none() {
                missing.push(family);
            }
        }
        assert!(
            missing.is_empty(),
            "catalog_source_for is missing entries for: {missing:?}"
        );
    }

    #[tokio::test]
    async fn configured_unknown_dotted_profile_fails_before_network() {
        let config = zeroclaw_config::schema::Config::default();
        let error = model_catalog_with_config_result(Some(&config), "hailo_ollama.typo")
            .await
            .expect_err("unknown dotted profile must fail closed");

        assert!(error.to_string().contains("does not exist"));
    }

    #[test]
    fn unknown_family_returns_none() {
        assert!(catalog_source_for("not_a_real_provider").is_none());
    }

    #[test]
    fn known_family_with_dual_sources_returns_both() {
        let (md, or) = catalog_source_for("xai").expect("xai is canonical");
        assert_eq!(md, Some("xai"));
        assert_eq!(or, Some("x-ai"));
    }

    #[test]
    fn grok_cli_family_uses_xai_openrouter_prefix() {
        let (md, or) = catalog_source_for("grok_cli").expect("grok_cli is registered");
        assert_eq!(md, Some("xai"));
        assert_eq!(or, Some("x-ai"));
    }

    #[test]
    fn local_only_family_returns_no_sources() {
        let (md, or) = catalog_source_for("llamacpp").expect("llamacpp is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn nearai_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("nearai").expect("nearai is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn standardcompute_family_uses_models_dev_catalog_source() {
        let (md, or) = catalog_source_for("standardcompute").expect("standardcompute is canonical");
        assert_eq!(md, Some("standardcompute"));
        assert_eq!(or, None);
    }

    #[test]
    fn obscurify_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("obscurify").expect("obscurify is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn martllm_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("martllm").expect("martllm is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn synap402_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("synap402").expect("synap402 is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn atmorouter_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("atmorouter").expect("atmorouter is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn aigrow_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("aigrow").expect("aigrow is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn commentllm_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("commentllm").expect("commentllm is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn droprouter_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("droprouter").expect("droprouter is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn gutsverse_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("gutsverse").expect("gutsverse is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn inference_net_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("inference_net").expect("inference_net is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn sidehop_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("sidehop").expect("sidehop is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn aimlapi_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("aimlapi").expect("aimlapi is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn parse_aimlapi_catalog_keeps_only_chat_completions_models() {
        let raw = r#"{
            "object": "list",
            "data": [
                {"id": "openai/gpt-5.6-luna", "type": "openai/chat-completions"},
                {"id": " deepseek/deepseek-v4.1-flash ", "type": "openai/chat-completions"},
                {"id": "flux/schnell", "type": "image"},
                {"id": "text-embedding-3-small", "type": "embedding"},
                {"id": "untyped-model"},
                {"id": "openai/gpt-5.6-luna", "type": "openai/chat-completions"}
            ]
        }"#;
        let ids = parse_aimlapi_catalog(raw.as_bytes()).unwrap();
        assert_eq!(
            ids,
            vec![
                "deepseek/deepseek-v4.1-flash".to_string(),
                "openai/gpt-5.6-luna".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn aimlapi_configured_alias_discovery_lists_only_chat_models() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer provider-test-credential"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "openai/gpt-5.6-luna", "type": "openai/chat-completions"},
                    {"id": "flux/schnell", "type": "image"},
                    {"id": "deepseek/deepseek-v4.1-flash", "type": "openai/chat-completions"},
                    {"id": "elevenlabs/v3", "type": "tts"},
                    {"id": "untyped/model"}
                ]
            })))
            .mount(&server)
            .await;
        let config: zeroclaw_config::schema::Config = toml::from_str(&format!(
            r#"
[providers.models.aimlapi.default]
uri = "{}/v1"
api_key = "provider-test-credential"
model = "openai/gpt-5.6-luna"
"#,
            server.uri()
        ))
        .unwrap();

        let (ids, _pricing, live) =
            model_catalog_with_config_result(Some(&config), "aimlapi.default")
                .await
                .unwrap();
        assert!(live);
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            vec!["deepseek/deepseek-v4.1-flash", "openai/gpt-5.6-luna"]
        );

        let provider = crate::create_model_provider_from_ref(&config, "aimlapi.default").unwrap();
        assert_eq!(
            provider.list_models().await.unwrap(),
            vec!["deepseek/deepseek-v4.1-flash", "openai/gpt-5.6-luna"]
        );
    }

    #[test]
    fn atlascloud_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("atlascloud").expect("atlascloud is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn trustedrouter_family_uses_public_provider_listing() {
        let (md, or) = catalog_source_for("trustedrouter").expect("trustedrouter is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn llmtr_family_uses_provider_catalog_source() {
        let (md, or) = catalog_source_for("llmtr").expect("llmtr is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn opper_family_uses_models_dev_catalog_source() {
        use crate::factory::CompatFamilySpec;
        use zeroclaw_config::schema::OpperModelProviderConfig;

        let (md, or) = catalog_source_for("opper").expect("opper is canonical");
        assert_eq!(md, Some("opper"));
        assert_eq!(
            md,
            <OpperModelProviderConfig as CompatFamilySpec>::MODELS_DEV_KEY
        );
        assert_eq!(or, None);
    }

    #[test]
    fn gmicloud_family_has_no_keyless_catalog_source() {
        let (md, or) = catalog_source_for("gmicloud").expect("gmicloud is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn aiapi_network_family_has_no_keyless_catalog_source() {
        let (md, or) = catalog_source_for("aiapi_network").expect("aiapi_network is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn anubisrouter_family_has_no_keyless_catalog_source() {
        let (md, or) = catalog_source_for("anubisrouter").expect("anubisrouter is canonical");
        assert_eq!(md, None);
        assert_eq!(or, None);
    }

    #[test]
    fn parse_openai_models_catalog_trims_filters_sorts_and_dedups() {
        let raw = r#"{
            "data": [
                {"id": " qwen/qwen3.5-flash "},
                {"id": ""},
                {"id": "deepseek-ai/deepseek-v4-pro"},
                {"id": "qwen/qwen3.5-flash"}
            ]
        }"#;
        let ids = parse_openai_models_catalog(raw.as_bytes()).unwrap();
        assert_eq!(
            ids,
            vec!["deepseek-ai/deepseek-v4-pro", "qwen/qwen3.5-flash"]
        );
    }

    #[test]
    fn parse_nearai_catalog_filters_to_chat_model_ids() {
        let raw = r#"{
            "models": [
                {
                    "modelId": "zai-org/GLM-5.1-FP8",
                    "metadata": {
                        "architecture": {
                            "inputModalities": ["text"],
                            "outputModalities": ["text"]
                        }
                    }
                },
                {
                    "modelId": "openai/privacy-filter",
                    "metadata": {
                        "architecture": {
                            "inputModalities": ["text"],
                            "outputModalities": ["text"]
                        }
                    }
                },
                {
                    "modelId": "Qwen/Qwen3-Embedding-0.6B",
                    "metadata": {
                        "architecture": {
                            "inputModalities": ["text"],
                            "outputModalities": ["embedding"]
                        }
                    }
                },
                {
                    "modelId": "incomplete",
                    "metadata": {
                        "architecture": {
                            "inputModalities": [],
                            "outputModalities": []
                        }
                    }
                }
            ]
        }"#;
        let ids = parse_nearai_catalog(raw.as_bytes()).unwrap();
        assert_eq!(ids, vec!["zai-org/GLM-5.1-FP8"]);
    }

    #[test]
    fn bespoke_family_with_only_models_dev() {
        let (md, or) = catalog_source_for("azure").expect("azure is canonical");
        assert_eq!(md, Some("azure"));
        assert_eq!(or, None);
    }

    #[test]
    fn bespoke_family_with_only_openrouter() {
        let (md, or) = catalog_source_for("ai21").expect("ai21 is canonical");
        assert_eq!(md, None);
        assert_eq!(or, Some("ai21"));
    }

    #[test]
    fn quickstart_sort_prefers_chat_and_coding_models() {
        let sorted = sort_model_catalog_for_chat(
            "openai",
            vec![
                "chatgpt-image-latest".into(),
                "text-embedding-ada-002".into(),
                "gpt-3.5-turbo".into(),
                "gpt-5".into(),
                "tts-1".into(),
            ],
        )
        .expect("chat model catalog");

        assert_eq!(sorted[0], "gpt-5");
        assert!(!sorted.iter().any(|m| m == "chatgpt-image-latest"));
        assert!(!sorted.iter().any(|m| m == "text-embedding-ada-002"));
        assert!(!sorted.iter().any(|m| m == "tts-1"));

        let sorted = sort_model_catalog_for_chat(
            "openrouter",
            vec![
                "ai21/jamba-mini".into(),
                "openai/gpt-4.1".into(),
                "some/image-model".into(),
                "anthropic/claude-sonnet-4".into(),
            ],
        )
        .expect("chat model catalog");
        assert_eq!(sorted[0], "anthropic/claude-sonnet-4");
        assert_eq!(sorted[1], "openai/gpt-4.1");
        assert!(!sorted.iter().any(|m| m == "some/image-model"));
    }

    #[tokio::test]
    async fn minimax_direct_catalog_uses_current_api_ids_without_network() {
        assert_eq!(
            list_models_for_family("minimax").await.unwrap(),
            vec!["MiniMax-M3.1-Flash", "MiniMax-M3"]
        );
    }

    #[tokio::test]
    async fn minimax_gateway_catalog_prefers_current_models_without_filtering() {
        let app = axum::Router::new().route(
            "/models",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "data": [
                        {"id": "minimax/minimax-m2.7"},
                        {"id": "minimax/minimax-m3"},
                        {"id": "openai/gpt-5"},
                        {"id": "minimax/minimax-m3.1-flash:free"}
                    ]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = ::zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut config = zeroclaw_config::schema::Config::default();
        let profile = config.providers.models.ensure("openai", "gateway").unwrap();
        profile.uri = Some(format!("http://{address}"));
        profile.api_key = Some("catalog-test-key".into());
        profile.model = Some("minimax/minimax-m2.7".into());
        let (models, _, live) = model_catalog_with_config_result(Some(&config), "openai.gateway")
            .await
            .unwrap();
        server.abort();
        assert!(live);
        assert_eq!(
            models,
            vec![
                "minimax/minimax-m3.1-flash:free",
                "minimax/minimax-m3",
                "minimax/minimax-m2.7",
                "openai/gpt-5",
            ]
        );
        assert_eq!(
            config
                .providers
                .models
                .find("openai", "gateway")
                .unwrap()
                .model
                .as_deref(),
            Some("minimax/minimax-m2.7")
        );
    }

    #[test]
    fn minimax_chat_choices_prefer_flash_and_retain_other_text_variants() {
        let models = [
            "MiniMax-M2.7",
            "MiniMax-M3",
            "MiniMax-M3.1-Flash",
            "MiniMax-M2.7-highspeed",
            "MiniMax-M1",
            "abab6.5s-chat",
            "MiniMax-Text-01",
            "MiniMax-VL-01",
            "minimax/minimax-01",
            "MiniMax-M3-preview",
        ];
        assert_eq!(
            sort_model_catalog_for_chat("minimax", models.map(String::from).to_vec()).unwrap(),
            vec![
                "MiniMax-M3.1-Flash",
                "MiniMax-M3",
                "abab6.5s-chat",
                "MiniMax-M1",
                "MiniMax-M2.7",
                "MiniMax-M2.7-highspeed",
                "MiniMax-M3-preview",
                "MiniMax-Text-01",
                "MiniMax-VL-01",
                "minimax/minimax-01",
            ]
        );
        assert_eq!(
            sort_model_catalog_for_chat("minimax", vec!["MiniMax-M2.7".into()]).unwrap(),
            vec!["MiniMax-M2.7"]
        );
    }

    #[test]
    fn opencode_free_route_is_ranked_before_m3_and_legacy_free_is_retained() {
        let models = vec![
            "opencode/minimax-m3".into(),
            "opencode/minimax-m2.1-free".into(),
            "opencode/minimax-m3.1-flash-free".into(),
            "custom/minimax-m2.1-free".into(),
            "custom/model".into(),
        ];
        let models = sort_model_catalog_for_chat("opencode", models).unwrap();
        assert_eq!(
            models,
            vec![
                "opencode/minimax-m3.1-flash-free",
                "opencode/minimax-m3",
                "opencode/minimax-m2.1-free",
                "custom/minimax-m2.1-free",
                "custom/model",
            ]
        );
    }

    #[test]
    fn minimax_gateway_choices_preserve_routes_other_vendors_and_non_text_models() {
        let mut models = [
            "openai/gpt-5",
            "minimax/minimax-m3",
            "minimax/minimax-m2.7:free",
            "minimax/speech-2.8-hd",
            "minimax/minimax-m3.1-flash:free",
            "minimax/video-01",
            "minimax-music3",
            "minimax-embedding-01",
            "custom/model",
            "minimax/minimax-m3-preview",
        ]
        .map(String::from)
        .to_vec();
        refresh_minimax_text_choices("minimax", &mut models);
        assert_eq!(
            models,
            vec![
                "minimax/minimax-m3.1-flash:free",
                "minimax/minimax-m3",
                "openai/gpt-5",
                "minimax/minimax-m2.7:free",
                "minimax/speech-2.8-hd",
                "minimax/video-01",
                "minimax-music3",
                "minimax-embedding-01",
                "custom/model",
                "minimax/minimax-m3-preview",
            ]
        );
        // A catalog with only M3 must not gain an unadvertised Flash route.
        let mut models = vec!["minimax/minimax-m3".into()];
        refresh_minimax_text_choices("minimax", &mut models);
        assert_eq!(models, vec!["minimax/minimax-m3"]);
        refresh_minimax_text_choices("opencode", &mut Vec::new());
    }

    #[test]
    fn quickstart_sort_returns_none_when_only_non_chat_models_exist() {
        let sorted = sort_model_catalog_for_chat(
            "openai",
            vec!["gpt-image-1.5".into(), "text-embedding-ada-002".into()],
        );

        assert!(sorted.is_none());
    }
}

//! Public provider factory resolution, including aliases and custom endpoints.

use zeroclaw::providers::{
    create_model_provider, create_model_provider_with_options, create_model_provider_with_url,
};

#[test]
fn factory_resolves_named_providers() {
    // The provider crate covers the canonical names and optional credentials.
    for name in ["kimi-code", "opencode-go", "ovhcloud"] {
        create_model_provider(name, Some("test-key"))
            .unwrap_or_else(|err| panic!("{name} should resolve: {err}"));
    }
}

#[test]
fn factory_resolves_provider_aliases() {
    for name in [
        "build.nvidia.com",
        "cloudflare-ai",
        "github-copilot",
        "google",
        "google-gemini",
        "grok",
        "kimi",
        "nvidia-nim",
        "opencode-zen",
        "ovh",
        "vercel-ai",
        "zhipu",
    ] {
        create_model_provider_with_url(name, Some("test-key"), None)
            .unwrap_or_else(|err| panic!("{name} should resolve: {err}"));
    }
    for name in ["aws-bedrock", "llama.cpp", "lm-studio"] {
        create_model_provider_with_url(name, None, None)
            .unwrap_or_else(|err| panic!("{name} should resolve: {err}"));
    }
}

#[test]
fn factory_accepts_custom_endpoints() {
    for name in [
        "anthropic-custom:https://api.example.com",
        "custom:http://localhost:8080",
        "custom:https://api.example.com/v1",
    ] {
        create_model_provider_with_url(name, Some("test-key"), None)
            .unwrap_or_else(|err| panic!("{name} should resolve: {err}"));
    }
}

#[test]
fn factory_accepts_base_url_overrides() {
    for (name, key, url) in [
        ("ollama", None, "http://192.168.1.100:11434"),
        (
            "openai",
            Some("test-key"),
            "https://custom-openai-proxy.example.com/v1",
        ),
    ] {
        create_model_provider_with_url(name, key, Some(url))
            .unwrap_or_else(|err| panic!("{name} should accept an API URL override: {err}"));
    }
}

#[test]
fn factory_custom_ftp_url_rejected() {
    let result = create_model_provider_with_url("custom:ftp://example.com", None, None);
    assert!(result.is_err(), "ftp scheme should be rejected");
    let err_msg = result.err().unwrap().to_string();
    assert!(
        err_msg.contains("http://") || err_msg.contains("https://"),
        "error should mention valid schemes: {err_msg}"
    );
}

#[test]
fn factory_custom_empty_url_rejected() {
    let result = create_model_provider_with_url("custom:", None, None);
    assert!(result.is_err(), "empty custom URL should be rejected");
}

#[test]
fn factory_unknown_provider_rejected() {
    let result = create_model_provider_with_url("nonexistent_provider_xyz", None, None);
    assert!(
        result.is_err(),
        "unknown model_provider name should be rejected"
    );
}

#[test]
fn factory_resolves_openai_codex_provider() {
    let options = zeroclaw::providers::ModelProviderRuntimeOptions::default();
    let result = create_model_provider_with_options("openai-codex", None, &options);
    assert!(
        result.is_ok(),
        "openai-codex model_provider should resolve: {}",
        result.err().map(|e| e.to_string()).unwrap_or_default()
    );
}

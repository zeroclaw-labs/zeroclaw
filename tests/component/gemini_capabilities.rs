//! Gemini model_provider capabilities and contract tests.

use zeroclaw::providers::create_model_provider_with_url;
use zeroclaw::providers::traits::ModelProvider;

fn gemini_model_provider() -> Box<dyn ModelProvider> {
    create_model_provider_with_url("gemini", Some("test-key"), None)
        .expect("Gemini model_provider should resolve with test key")
}

// ─────────────────────────────────────────────────────────────────────────────
// Capabilities declaration
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn gemini_reports_modern_capabilities() {
    let model_provider = gemini_model_provider();
    let caps = model_provider.capabilities();
    assert!(
        caps.native_tool_calling,
        "Gemini should advertise native tool calling by default"
    );
    assert!(
        caps.prompt_caching,
        "Gemini should advertise prompt caching support"
    );
    assert!(
        caps.extended_thinking,
        "Gemini should advertise extended thinking support"
    );
}

#[test]
fn gemini_reports_vision_support() {
    let model_provider = gemini_model_provider();
    let caps = model_provider.capabilities();
    assert!(caps.vision, "Gemini should report vision support");
}

#[test]
fn gemini_supports_native_tools_returns_true() {
    let model_provider = gemini_model_provider();
    assert!(
        model_provider.supports_native_tools(),
        "supports_native_tools() must be true by default for native Gemini function calling"
    );
}

#[test]
fn gemini_supports_vision_returns_true() {
    let model_provider = gemini_model_provider();
    assert!(model_provider.supports_vision());
}

// ─────────────────────────────────────────────────────────────────────────────
// Tool conversion contract
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn gemini_convert_tools_returns_native_declarations() {
    use zeroclaw::providers::traits::ToolsPayload;
    use zeroclaw::tools::ToolSpec;

    let model_provider = gemini_model_provider();
    let tools = vec![ToolSpec::new(
        "memory_store".to_string(),
        "Store a value in memory".to_string(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"},
                "value": {"type": "string"}
            },
            "required": ["key", "value"]
        }),
    )];

    let payload = model_provider.convert_tools(&tools);
    match payload {
        ToolsPayload::Gemini {
            function_declarations,
        } => {
            assert_eq!(function_declarations.len(), 1);
            assert_eq!(function_declarations[0]["name"], "memory_store");
        }
        other => panic!("Gemini should return ToolsPayload::Gemini by default, got {other:?}"),
    }
}

#[test]
fn gemini_convert_tools_falls_back_to_prompt_guided_when_native_tools_disabled() {
    use zeroclaw::providers::traits::ToolsPayload;
    use zeroclaw::tools::ToolSpec;

    let model_provider = zeroclaw_providers::gemini::GeminiModelProvider::builder("default")
        .api_key(Some("test-key"))
        .native_tools_enabled(Some(false))
        .build();
    assert!(!model_provider.supports_native_tools());

    let tools = vec![ToolSpec::new(
        "memory_store".to_string(),
        "Store a value in memory".to_string(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"}
            }
        }),
    )];

    let payload = model_provider.convert_tools(&tools);
    assert!(
        matches!(payload, ToolsPayload::PromptGuided { .. }),
        "Gemini must fall back to PromptGuided when native_tools is disabled"
    );
}

//! Compatibility re-export of `zeroclaw_kernel::composition`.

pub use zeroclaw_kernel::composition::*;

#[cfg(all(test, unix))]
mod supplied_only_traps;

/// Scripted providers that emit XML tool calls must opt into text extraction.
#[cfg(test)]
pub(crate) fn text_tool_test_config(
    provider: &str,
    model: &str,
) -> zeroclaw_config::schema::Config {
    zeroclaw_config::schema::Config {
        providers: serde_json::from_value(serde_json::json!({
            "connections": {"fixture": {"kind": "custom", "uri": "http://127.0.0.1:9"}},
            "models": {(provider): {"capability": "chat", "provider": "fixture",
                "model": model, "options": {"extract_text_tool_calls": true}}}
        }))
        .unwrap(),
        ..Default::default()
    }
}

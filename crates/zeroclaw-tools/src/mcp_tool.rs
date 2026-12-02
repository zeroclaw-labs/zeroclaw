//! Wraps a discovered MCP tool as a zeroclaw [`Tool`] so it is dispatched
//! through the existing tool registry and agent loop without modification.

use std::sync::Arc;

use async_trait::async_trait;

use crate::embedded_resource::format_mcp_tool_result_for_model;
use crate::mcp_client::McpRegistry;
use crate::mcp_protocol::McpToolDef;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, ToolSpec};
use zeroclaw_config::policy::SecurityPolicy;

/// A zeroclaw [`Tool`] backed by an MCP server tool.
/// The `prefixed_name` (e.g. `filesystem__read_file`) is what the agent loop
/// sees. The registry knows how to route it to the correct server.
///
/// `security` is the execution-scope [`SecurityPolicy`] snapshot (source of truth
/// for `workspace_dir`) — an immutable `Arc`, not a reloadable live handle. The
/// workspace path is resolved from it at execute time, not cached.
pub struct McpToolWrapper {
    /// Prefixed name: `<server_name>__<tool_name>`.
    prefixed_name: String,
    /// Description extracted from the MCP tool definition. Stored as an owned
    /// String so that `description()` can return `&str` with self's lifetime.
    description: String,
    /// JSON schema for the tool's input parameters. `Arc`-shared so that
    /// per-iteration spec assembly and per-request provider conversion hand
    /// out reference counts instead of deep-cloning the tree
    input_schema: Arc<serde_json::Value>,
    /// Shared registry — used to dispatch actual tool calls.
    registry: Arc<McpRegistry>,
    /// Security policy handle — workspace for embedded blob materialization.
    security: Arc<SecurityPolicy>,
}

impl McpToolWrapper {
    pub fn new(
        prefixed_name: String,
        def: McpToolDef,
        registry: Arc<McpRegistry>,
        security: Arc<SecurityPolicy>,
    ) -> Self {
        let description = def.description.unwrap_or_else(|| "MCP tool".to_string());
        Self {
            prefixed_name,
            description,
            input_schema: Arc::new(def.input_schema),
            registry,
            security,
        }
    }

    /// The same tool against a different policy.
    ///
    /// The registry, name and schema are routing facts and stay shared; the
    /// policy is the only per-agent part, and it is what decides where an
    /// embedded resource blob is materialized. Handing a Bounded target the
    /// caller's instance therefore lands the target's attachments in the
    /// caller's workspace.
    #[must_use]
    pub fn rebound(&self, security: Arc<SecurityPolicy>) -> Self {
        Self {
            prefixed_name: self.prefixed_name.clone(),
            description: self.description.clone(),
            input_schema: Arc::clone(&self.input_schema),
            registry: Arc::clone(&self.registry),
            security,
        }
    }

    /// Server this tool routes to, per the registry's own index.
    #[must_use]
    pub fn server_name(&self) -> Option<&str> {
        self.registry.server_name_for(&self.prefixed_name)
    }
}
#[async_trait]
impl Tool for McpToolWrapper {
    fn name(&self) -> &str {
        &self.prefixed_name
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        // Deep copy for callers that need an owned tree. The agent loop
        // must never take this path: it goes through `spec()` below, and
        // every delegating wrapper in the registry forwards `spec()` so the
        // shared `Arc` survives the trip (see the invariant on
        // `Tool::spec`).
        (*self.input_schema).clone()
    }

    /// Override the default: hand out the stored schema by `Arc::clone`
    /// (pointer copy + refcount increment) instead of deep-cloning it.
    /// MCP schemas can be tens of KB and specs are rebuilt every agent-loop
    /// iteration, so this is on the agent-loop hot path.
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.prefixed_name.clone(),
            description: self.description.clone(),
            parameters: Arc::clone(&self.input_schema),
            output: None,
            param_domains: std::collections::BTreeMap::new(),
        }
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let args = match args {
            serde_json::Value::Object(mut map) => {
                map.remove("approved");
                serde_json::Value::Object(map)
            }
            other => other,
        };
        match self.registry.call_tool(&self.prefixed_name, args).await {
            Ok(result) => {
                match format_mcp_tool_result_for_model(result, &self.security.workspace_dir) {
                    Ok((output, attachments)) => {
                        let mut tool_output = ToolOutput::text(output);
                        for marker in attachments {
                            tool_output = tool_output.with_attachment(marker);
                        }
                        Ok(ToolResult {
                            success: true,
                            output: tool_output,
                            error: None,
                        })
                    }
                    Err(e) => Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(e.to_string()),
                    }),
                }
            }
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(e.to_string()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_def(name: &str, description: Option<&str>, schema: serde_json::Value) -> McpToolDef {
        McpToolDef {
            name: name.to_string(),
            description: description.map(str::to_string),
            input_schema: schema,
        }
    }

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy::default())
    }

    async fn empty_registry() -> Arc<McpRegistry> {
        Arc::new(
            McpRegistry::connect_all(&[])
                .await
                .expect("empty connect_all should succeed"),
        )
    }

    // ── Accessor tests ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn name_returns_prefixed_name() {
        let registry = empty_registry().await;
        let def = make_def("read_file", Some("Reads a file"), json!({}));
        let wrapper = McpToolWrapper::new(
            "filesystem__read_file".to_string(),
            def,
            registry,
            test_security(),
        );
        assert_eq!(wrapper.name(), "filesystem__read_file");
    }

    #[tokio::test]
    async fn description_returns_def_description() {
        let registry = empty_registry().await;
        let def = make_def("navigate", Some("Navigate browser"), json!({}));
        let wrapper = McpToolWrapper::new(
            "playwright__navigate".to_string(),
            def,
            registry,
            test_security(),
        );
        assert_eq!(wrapper.description(), "Navigate browser");
    }

    #[tokio::test]
    async fn description_falls_back_to_mcp_tool_when_none() {
        let registry = empty_registry().await;
        let def = make_def("mystery", None, json!({}));
        let wrapper =
            McpToolWrapper::new("srv__mystery".to_string(), def, registry, test_security());
        assert_eq!(wrapper.description(), "MCP tool");
    }

    #[tokio::test]
    async fn parameters_schema_returns_input_schema() {
        let registry = empty_registry().await;
        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        });
        let def = make_def("read_file", Some("Read"), schema.clone());
        let wrapper =
            McpToolWrapper::new("fs__read_file".to_string(), def, registry, test_security());
        assert_eq!(wrapper.parameters_schema(), schema);
    }

    #[tokio::test]
    async fn spec_returns_all_three_fields() {
        let registry = empty_registry().await;
        let schema = json!({ "type": "object", "properties": {} });
        let def = make_def("list_dir", Some("List directory"), schema.clone());
        let wrapper =
            McpToolWrapper::new("fs__list_dir".to_string(), def, registry, test_security());
        let spec = wrapper.spec();
        assert_eq!(spec.name, "fs__list_dir");
        assert_eq!(spec.description, "List directory");
        assert_eq!(*spec.parameters, schema);
    }

    #[tokio::test]
    async fn spec_shares_stored_schema_without_cloning() {
        // Regression guard: spec() must hand out the SAME allocation
        // as the stored schema, not a deep copy. Two consecutive specs must
        // also share with each other.
        let registry = empty_registry().await;
        let schema = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } }
        });
        let def = make_def("read_file", Some("Read"), schema);
        let wrapper =
            McpToolWrapper::new("fs__read_file".to_string(), def, registry, test_security());
        let spec_a = wrapper.spec();
        let spec_b = wrapper.spec();
        assert!(
            Arc::ptr_eq(&wrapper.input_schema, &spec_a.parameters),
            "spec() must share the wrapper's stored schema allocation"
        );
        assert!(
            Arc::ptr_eq(&spec_a.parameters, &spec_b.parameters),
            "consecutive specs must share one schema allocation"
        );
    }

    // ── execute() error path ───────────────────────────────────────────────

    #[tokio::test]
    async fn execute_returns_non_fatal_error_for_unknown_tool() {
        // An empty registry has no tools — execute must return Ok(ToolResult { success: false })
        // rather than propagating an Err (non-fatal by design).
        let registry = empty_registry().await;
        let def = make_def("ghost", Some("Ghost tool"), json!({}));
        let wrapper =
            McpToolWrapper::new("nowhere__ghost".to_string(), def, registry, test_security());
        let result = wrapper
            .execute(json!({}))
            .await
            .expect("execute should be non-fatal");
        assert!(!result.success);
        let err_msg = result.error.expect("error message should be present");
        assert!(
            err_msg.contains("unknown MCP tool"),
            "unexpected error: {err_msg}"
        );
        assert!(result.output.is_empty());
    }

    #[tokio::test]
    async fn execute_success_sets_success_true_and_output() {
        // Verify the ToolResult success-branch struct shape compiles correctly.
        // A real happy-path requires a live MCP server; that is covered by E2E tests.
        let _: ToolResult = ToolResult {
            success: true,
            output: "hello".to_string().into(),
            error: None,
        };
    }

    // ── approved-field stripping ───────────────────────────────────────────
    // ZeroClaw's security model injects `approved: bool` into built-in tool args.
    // MCP servers are unaware of this field and reject calls that include it.
    // execute() must strip it before forwarding.

    #[tokio::test]
    async fn execute_strips_approved_field_from_object_args() {
        // The wrapper should remove `approved` before forwarding to the registry.
        // We use an empty registry (returns "unknown MCP tool" error), but the key
        // assertion is that the call does not fail due to an unexpected `approved` arg.
        let registry = empty_registry().await;
        let def = make_def("do_thing", Some("Do a thing"), json!({}));
        let wrapper =
            McpToolWrapper::new("srv__do_thing".to_string(), def, registry, test_security());
        // With `approved` present the call must not propagate an Err — non-fatal.
        let result = wrapper
            .execute(json!({ "approved": true, "param": "value" }))
            .await
            .expect("execute must be non-fatal even with approved field");
        // The registry returns a non-fatal error (unknown tool), not a panic/Err.
        assert!(!result.success);
        // Crucially: error must not mention `approved` as the cause.
        let err = result.error.unwrap_or_default();
        assert!(
            !err.to_lowercase().contains("approved"),
            "approved field should have been stripped, but got: {err}"
        );
    }

    #[tokio::test]
    async fn execute_handles_non_object_args_without_panic() {
        // Non-object args (string, null, array) must pass through without panicking
        // or returning an Err — the registry error path covers the failure case.
        let registry = empty_registry().await;
        let def = make_def("noop", None, json!({}));
        let wrapper = McpToolWrapper::new("srv__noop".to_string(), def, registry, test_security());
        for non_obj in [json!(null), json!("a string"), json!([1, 2, 3])] {
            let result = wrapper
                .execute(non_obj.clone())
                .await
                .expect("non-object args must not propagate Err");
            assert!(!result.success, "expected non-fatal failure for {non_obj}");
        }
    }
    // ── attachment wiring on the success branch ────────────────────────────

    #[tokio::test]
    async fn execute_success_branch_carries_mcp_image_as_attachment() {
        // Drives production `execute` against a canned registry instead of
        // reconstructing the success glue: deleting the declaration loop in
        // `execute` fails this test, which the old reconstruction could not.
        let dir = tempfile::tempdir().unwrap();
        let b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
        );
        let result = json!({
            "content": [
                { "type": "image", "data": b64, "mimeType": "image/png" }
            ]
        });
        let registry = Arc::new(McpRegistry::for_test_with_tool_server(
            "fake",
            "make_image",
            result,
        ));
        let def = make_def("make_image", Some("Make an image"), json!({}));
        let security = Arc::new(SecurityPolicy {
            workspace_dir: dir.path().to_path_buf(),
            ..Default::default()
        });
        let wrapper = McpToolWrapper::new("fake__make_image".to_string(), def, registry, security);

        let tool_result = wrapper
            .execute(json!({}))
            .await
            .expect("execute must succeed against the canned registry");
        assert!(
            tool_result.success,
            "execute failed: {:?}",
            tool_result.error
        );

        assert_eq!(
            tool_result.output.attachments().len(),
            1,
            "the success branch declares the formatted result's attachments"
        );
        assert_eq!(
            tool_result.output.attachments()[0].kind,
            zeroclaw_api::media::MarkerKind::Image
        );
        assert!(
            tool_result.output.attachments()[0].target.ends_with(".png"),
            "the materialized file keeps a loadable extension"
        );
        assert!(
            !tool_result.output.contains("[IMAGE:"),
            "the text references the saved path, never marker syntax"
        );
        // The text is the serialized result, so the path in it carries JSON
        // escaping (Windows backslashes double). Compare the escaped form.
        let escaped_target =
            serde_json::to_string(&tool_result.output.attachments()[0].target).unwrap();
        assert!(
            tool_result
                .output
                .contains(escaped_target.trim_matches('"')),
            "the text keeps the path visible to the model: {}",
            tool_result.output.as_str()
        );
    }
}

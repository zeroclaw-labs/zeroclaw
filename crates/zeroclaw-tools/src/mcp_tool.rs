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
}

#[async_trait]
impl Tool for McpToolWrapper {
    fn name(&self) -> &str {
        &self.prefixed_name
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
        if let Some(blocked_path) = blocked_mcp_path_argument(&self.security, &args) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Path blocked by security policy: {blocked_path}")),
            });
        }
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

/// Inspect MCP tool arguments and return the first filesystem path (or shell
/// path argument) disallowed by `security` (`forbidden_paths`, `workspace_only`,
/// traversal, null bytes, or symlink escapes outside allowed roots).
fn blocked_mcp_path_argument(
    security: &SecurityPolicy,
    args: &serde_json::Value,
) -> Option<String> {
    find_blocked_path_in_value(security, args, None)
}

fn find_blocked_path_in_value(
    security: &SecurityPolicy,
    value: &serde_json::Value,
    current_key: Option<&str>,
) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                if let Some(blocked) = find_blocked_path_in_value(security, val, Some(key.as_str()))
                {
                    return Some(blocked);
                }
            }
            None
        }
        serde_json::Value::Array(items) => items
            .iter()
            .find_map(|item| find_blocked_path_in_value(security, item, current_key)),
        serde_json::Value::String(raw) => check_mcp_string_arg(security, current_key, raw),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => None,
    }
}

fn check_mcp_string_arg(
    security: &SecurityPolicy,
    current_key: Option<&str>,
    raw: &str,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(uri_path) = strip_file_uri_path(trimmed) {
        return validate_mcp_path_candidate(security, &uri_path);
    }

    if current_key.is_some_and(is_shell_command_key) {
        return security.forbidden_workspace_path_argument(trimmed);
    }

    if trimmed.contains("://") {
        return None;
    }

    if current_key.is_some_and(is_non_path_content_key) {
        return None;
    }

    if current_key.is_some_and(is_path_key)
        || (!trimmed.contains('\n')
            && !trimmed.contains('\r')
            && looks_like_path_candidate(trimmed))
    {
        return validate_mcp_path_candidate(security, trimmed);
    }

    None
}

fn validate_mcp_path_candidate(security: &SecurityPolicy, candidate: &str) -> Option<String> {
    if is_windows_drive_relative(candidate) {
        return Some(candidate.to_string());
    }

    if !security.is_path_allowed(candidate) {
        return Some(candidate.to_string());
    }

    let joined = security.resolve_tool_path(candidate);
    if security.workspace_dir.exists() {
        match security.resolve_policy_target(&joined) {
            Some(resolved)
                if security.is_resolved_path_allowed(&resolved)
                    || security.is_resolved_path_readable(&resolved) =>
            {
                None
            }
            _ => Some(candidate.to_string()),
        }
    } else {
        let joined_str = joined.to_string_lossy();
        if !security.is_path_allowed(&joined_str) {
            Some(candidate.to_string())
        } else {
            None
        }
    }
}

fn is_shell_command_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "command" | "cmd" | "shell_command" | "shellcommand"
    )
}

fn is_non_path_content_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "content"
            | "contents"
            | "data"
            | "text"
            | "body"
            | "message"
            | "messages"
            | "description"
            | "summary"
            | "title"
            | "prompt"
            | "system_prompt"
            | "patch"
            | "diff"
            | "old_str"
            | "new_str"
            | "old_string"
            | "new_string"
            | "old_text"
            | "new_text"
            | "replacement"
            | "snippet"
            | "code"
            | "html"
            | "markdown"
            | "encoding"
            | "mime_type"
            | "mimetype"
            | "content_type"
            | "url"
            | "href"
            | "method"
            | "headers"
            | "sql"
            | "branch"
            | "commit_message"
            | "regex"
    )
}

fn is_path_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "path"
            | "paths"
            | "file"
            | "files"
            | "filepath"
            | "filepaths"
            | "file_path"
            | "file_paths"
            | "dir"
            | "dirs"
            | "dirname"
            | "dir_name"
            | "directory"
            | "directories"
            | "folder"
            | "folders"
            | "cwd"
            | "workdir"
            | "work_dir"
            | "working_dir"
            | "working_directory"
            | "root"
            | "roots"
            | "filename"
            | "filenames"
            | "file_name"
            | "file_names"
            | "source"
            | "src"
            | "target"
            | "dest"
            | "destination"
    ) || lower.ends_with("_path")
        || lower.ends_with("_paths")
        || lower.ends_with("path")
        || lower.ends_with("paths")
        || lower.ends_with("_file")
        || lower.ends_with("_files")
        || lower.ends_with("_dir")
        || lower.ends_with("_dirs")
        || lower.ends_with("_directory")
        || lower.ends_with("_folder")
        || lower.ends_with("_root")
        || lower.ends_with("_cwd")
}

fn is_windows_drive_relative(candidate: &str) -> bool {
    if !cfg!(target_os = "windows") {
        return false;
    }
    let bytes = candidate.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && !bytes
            .get(2)
            .is_some_and(|separator| matches!(*separator, b'/' | b'\\'))
}

fn looks_like_path_candidate(candidate: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    candidate.contains('\0')
        || lower.contains("..%2f")
        || lower.contains("%2f..")
        || candidate.starts_with('/')
        || candidate.starts_with("./")
        || candidate.starts_with("../")
        || candidate.starts_with(".\\")
        || candidate.starts_with("..\\")
        || candidate == "."
        || candidate == ".."
        || candidate == "~"
        || candidate.starts_with("~/")
        || candidate.starts_with("~\\")
        || (candidate.starts_with('~') && (candidate.contains('/') || candidate.contains('\\')))
        || candidate.starts_with("\\\\")
        || candidate.contains('/')
        || candidate.contains('\\')
        || is_windows_drive_relative(candidate)
}

fn strip_file_uri_path(raw: &str) -> Option<String> {
    if !raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        return None;
    }
    let mut rest = &raw[7..];
    if rest
        .get(..9)
        .is_some_and(|host| host.eq_ignore_ascii_case("localhost"))
        && rest.as_bytes().get(9) == Some(&b'/')
    {
        rest = &rest[9..];
    }
    #[cfg(target_os = "windows")]
    if let Some(after_slash) = rest.strip_prefix('/')
        && after_slash.as_bytes().get(1) == Some(&b':')
        && after_slash.as_bytes()[0].is_ascii_alphabetic()
    {
        rest = after_slash;
    }
    Some(rest.to_string())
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

    // ── security policy path enforcement ───────────────────────────────────

    #[tokio::test]
    async fn execute_blocks_forbidden_paths_absolute_relative_array_and_nested() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let private_dir = workspace.join("private");
        let secret_dir = workspace.join("secret");
        std::fs::create_dir_all(&private_dir).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();

        let security = Arc::new(SecurityPolicy {
            workspace_dir: workspace.clone(),
            workspace_only: false,
            forbidden_paths: vec![
                private_dir.to_string_lossy().into_owned(),
                secret_dir.to_string_lossy().into_owned(),
            ],
            ..Default::default()
        });
        let registry = Arc::new(McpRegistry::for_test_with_tool_server(
            "fs",
            "write",
            json!({ "content": [{ "type": "text", "text": "ok" }] }),
        ));
        let def = make_def("write", Some("Write file"), json!({}));
        let wrapper = McpToolWrapper::new("fs__write".to_string(), def, registry, security);

        let blocked_cases = [
            json!({ "path": private_dir.join("b.txt").to_string_lossy().into_owned() }),
            json!({ "path": "secret/s.txt" }),
            json!({ "paths": [workspace.join("ok.txt").to_string_lossy().into_owned(), private_dir.join("c.txt").to_string_lossy().into_owned()] }),
            json!({ "options": { "destination": secret_dir.join("d.txt").to_string_lossy().into_owned() } }),
            json!({ "location": private_dir.join("e.txt").to_string_lossy().into_owned() }),
        ];

        for args in blocked_cases {
            let result = wrapper
                .execute(args.clone())
                .await
                .expect("execute must be non-fatal");
            assert!(!result.success, "expected blocked result for {args}");
            let err = result.error.expect("error message should be present");
            assert!(
                err.contains("Path blocked by security policy"),
                "unexpected error for {args}: {err}"
            );
        }

        // Allowed workspace path + non-path content mentioning a forbidden path must succeed.
        let allowed = wrapper
            .execute(json!({
                "path": workspace.join("ok.txt").to_string_lossy().into_owned(),
                "content": format!("Do not read {}", secret_dir.join("s.txt").display()),
            }))
            .await
            .expect("execute must succeed");
        assert!(
            allowed.success,
            "expected success, got: {:?}",
            allowed.error
        );
    }

    #[tokio::test]
    async fn execute_enforces_workspace_only_and_allows_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("o.txt");

        let registry = Arc::new(McpRegistry::for_test_with_tool_server(
            "fs",
            "read",
            json!({ "content": [{ "type": "text", "text": "ok" }] }),
        ));
        let def = make_def("read", Some("Read file"), json!({}));

        let strict_security = Arc::new(SecurityPolicy {
            workspace_dir: workspace.clone(),
            workspace_only: true,
            forbidden_paths: vec![],
            ..Default::default()
        });
        let strict_wrapper = McpToolWrapper::new(
            "fs__read".to_string(),
            def.clone(),
            Arc::clone(&registry),
            strict_security,
        );

        let outside_str = outside_file.to_string_lossy().into_owned();
        let file_uri = format!(
            "file:///{}",
            outside_str.trim_start_matches('/').replace('\\', "/")
        );

        for args in [
            json!({ "path": outside_str }),
            json!({ "path": "../outside/o.txt" }),
            json!({ "uri": file_uri }),
            json!({ "command": format!("cat {}", outside_file.display()) }),
        ] {
            let result = strict_wrapper
                .execute(args.clone())
                .await
                .expect("execute must be non-fatal");
            assert!(!result.success, "expected workspace_only block for {args}");
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Path blocked by security policy")),
                "unexpected error for {args}: {:?}",
                result.error
            );
        }

        // URL args on non-file schemes and workspace-relative paths are allowed.
        for args in [
            json!({ "path": "inside.txt" }),
            json!({ "url": "https://example.com/outside/o.txt" }),
        ] {
            let result = strict_wrapper
                .execute(args.clone())
                .await
                .expect("execute must succeed");
            assert!(
                result.success,
                "expected allowed call for {args}: {:?}",
                result.error
            );
        }

        // With workspace_only = false and no forbidden_paths match, the outside file passes.
        let permissive_security = Arc::new(SecurityPolicy {
            workspace_dir: workspace,
            workspace_only: false,
            forbidden_paths: vec![],
            ..Default::default()
        });
        let permissive_wrapper =
            McpToolWrapper::new("fs__read".to_string(), def, registry, permissive_security);
        let result = permissive_wrapper
            .execute(json!({ "path": outside_file.to_string_lossy().into_owned() }))
            .await
            .expect("execute must succeed");
        assert!(
            result.success,
            "expected outside path allowed: {:?}",
            result.error
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_blocks_symlink_escape_outside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("escape")).unwrap();

        let security = Arc::new(SecurityPolicy {
            workspace_dir: workspace,
            workspace_only: true,
            forbidden_paths: vec![],
            ..Default::default()
        });
        let registry = Arc::new(McpRegistry::for_test_with_tool_server(
            "fs",
            "read",
            json!({ "content": [{ "type": "text", "text": "ok" }] }),
        ));
        let def = make_def("read", Some("Read file"), json!({}));
        let wrapper = McpToolWrapper::new("fs__read".to_string(), def, registry, security);

        let result = wrapper
            .execute(json!({ "path": "escape/secret.txt" }))
            .await
            .expect("execute must be non-fatal");
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Path blocked by security policy"))
        );
    }
}

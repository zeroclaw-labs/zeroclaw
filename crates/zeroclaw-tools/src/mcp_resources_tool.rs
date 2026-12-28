//! Built-in tool exposing MCP resources (`list` / `read`) across all servers.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use crate::mcp_client::McpRegistry;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;

/// Generic MCP resource access tool. Routes through `McpRegistry`.
pub struct McpResourcesTool {
    registry: Arc<McpRegistry>,
    security: Option<Arc<SecurityPolicy>>,
}

impl McpResourcesTool {
    pub fn new(registry: Arc<McpRegistry>) -> Self {
        Self {
            registry,
            security: None,
        }
    }

    pub fn with_security(mut self, security: Arc<SecurityPolicy>) -> Self {
        self.security = Some(security);
        self
    }

    fn ok(output: String) -> ToolResult {
        ToolResult {
            success: true,
            output: output.into(),
            error: None,
        }
    }
    fn fail(msg: impl Into<String>) -> ToolResult {
        ToolResult {
            success: false,
            output: ToolOutput::default(),
            error: Some(msg.into()),
        }
    }
}

zeroclaw_api::tool_attribution!(
    McpResourcesTool,
    ::zeroclaw_api::attribution::ToolKind::Plugin
);

#[async_trait]
impl Tool for McpResourcesTool {
    fn name(&self) -> &str {
        "mcp_resources"
    }

    fn description(&self) -> &str {
        "List or read resources exposed by connected MCP servers. \
         action=list [server,cursor] returns available resources (uris are \
         prefixed `<server>__<uri>`); action=read uri=<prefixed-uri> returns \
         the resource contents."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "read"] },
                "server": { "type": "string", "description": "Filter list to one server." },
                "cursor": { "type": "string", "description": "Pagination cursor for list; requires `server` (per-server opaque token)." },
                "uri": { "type": "string", "description": "Prefixed resource uri for read." }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let mut map = match args {
            serde_json::Value::Object(m) => m,
            _ => return Ok(Self::fail("arguments must be an object")),
        };
        map.remove("approved");

        let action = match map.get("action").and_then(|v| v.as_str()) {
            Some(a) => a.to_string(),
            None => return Ok(Self::fail("missing required `action` (list|read)")),
        };

        match action.as_str() {
            "list" => {
                let server_filter = map.get("server").and_then(|v| v.as_str());
                let cursor = map
                    .get("cursor")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                match (server_filter, cursor) {
                    // Single-server pagination: cursor is an opaque per-server
                    // token, so it is only meaningful with an explicit `server`.
                    (Some(server), cursor) => {
                        match self.registry.list_server_resources(server, cursor).await {
                            Ok((defs, next_cursor)) => {
                                let body = json!({ "resources": defs, "next_cursor": next_cursor });
                                match serde_json::to_string_pretty(&body) {
                                    Ok(s) => Ok(Self::ok(s)),
                                    Err(e) => Ok(Self::fail(format!(
                                        "failed to serialize resources: {e}"
                                    ))),
                                }
                            }
                            Err(e) => Ok(Self::fail(e.to_string())),
                        }
                    }
                    // Cross-server aggregate has no well-defined single cursor.
                    (None, Some(_)) => Ok(Self::fail(
                        "`cursor` requires a `server` (pagination is per-server); \
                         omit `cursor` for an all-server list",
                    )),
                    (None, None) => {
                        let all = self.registry.list_all_resources().await;
                        let defs: Vec<_> = all.into_iter().map(|(_, def)| def).collect();
                        match serde_json::to_string_pretty(&defs) {
                            Ok(s) => Ok(Self::ok(s)),
                            Err(e) => Ok(Self::fail(format!("failed to serialize resources: {e}"))),
                        }
                    }
                }
            }
            "read" => {
                let uri = match map.get("uri").and_then(|v| v.as_str()) {
                    Some(u) if !u.is_empty() => u.to_string(),
                    _ => return Ok(Self::fail("`read` requires a non-empty `uri`")),
                };
                if let Some(security) = &self.security
                    && let Some((server, raw_uri)) = McpRegistry::split_prefixed(&uri)
                {
                    let server_ctx = self.registry.server_path_context(&server);
                    if server_ctx.is_none_or(|ctx| ctx.enforce_path_policy)
                        && let Some(blocked) = crate::mcp_tool::check_mcp_string_arg(
                            security,
                            server_ctx,
                            Some("uri"),
                            &raw_uri,
                        )
                    {
                        return Ok(Self::fail(format!(
                            "Path blocked by security policy: {blocked}"
                        )));
                    }
                }
                match self.registry.read_resource(&uri).await {
                    Ok(contents) => {
                        let server = McpRegistry::split_prefixed(&uri)
                            .map(|(s, _)| s)
                            .unwrap_or_default();
                        let wrapped =
                            crate::mcp_context::wrap_resource_contents(&server, &uri, &contents);
                        Ok(Self::ok(wrapped))
                    }
                    Err(e) => Ok(Self::fail(e.to_string())),
                }
            }
            other => Ok(Self::fail(format!(
                "unknown action `{other}` (expected list|read)"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    async fn empty_registry() -> Arc<McpRegistry> {
        Arc::new(McpRegistry::connect_all(&[]).await.unwrap())
    }

    #[tokio::test]
    async fn missing_action_is_non_fatal_error() {
        let tool = McpResourcesTool::new(empty_registry().await);
        let res = tool.execute(json!({})).await.unwrap();
        assert!(!res.success);
        assert!(res.error.unwrap().contains("action"));
    }

    #[tokio::test]
    async fn read_without_uri_is_non_fatal_error() {
        let tool = McpResourcesTool::new(empty_registry().await);
        let res = tool.execute(json!({ "action": "read" })).await.unwrap();
        assert!(!res.success);
        assert!(res.error.unwrap().to_lowercase().contains("uri"));
    }

    #[tokio::test]
    async fn read_strips_approved_field() {
        let tool = McpResourcesTool::new(empty_registry().await);
        // unknown server (empty registry) → non-fatal error, but NOT about `approved`.
        let res = tool
            .execute(json!({ "action": "read", "uri": "srv__u", "approved": true }))
            .await
            .unwrap();
        assert!(!res.success);
        assert!(!res.error.unwrap().to_lowercase().contains("approved"));
    }

    #[tokio::test]
    async fn list_cursor_without_server_is_rejected() {
        // A cursor is a per-server opaque token; supplying it without a `server`
        // for the all-server aggregate must fail with a clear, non-fatal error
        // (regression: cursor was previously advertised but silently ignored).
        let tool = McpResourcesTool::new(empty_registry().await);
        let res = tool
            .execute(json!({ "action": "list", "cursor": "abc" }))
            .await
            .unwrap();
        assert!(!res.success);
        let err = res.error.unwrap();
        assert!(err.contains("cursor"), "got: {err}");
        assert!(err.contains("server"), "got: {err}");
    }

    #[tokio::test]
    async fn list_cursor_with_unknown_server_reaches_server_path() {
        // With a `server`, the cursor is threaded to the per-server path. An
        // empty registry has no such server, so this surfaces the server-path
        // error ("unknown MCP server") — proving the cursor branch is taken
        // rather than the all-server branch (which would ignore the cursor).
        let tool = McpResourcesTool::new(empty_registry().await);
        let res = tool
            .execute(json!({ "action": "list", "server": "ghost", "cursor": "abc" }))
            .await
            .unwrap();
        assert!(!res.success);
        assert!(
            res.error.unwrap().contains("unknown MCP server"),
            "cursor+server must take the per-server path"
        );
    }

    #[tokio::test]
    async fn name_and_schema_are_stable() {
        let tool = McpResourcesTool::new(empty_registry().await);
        assert_eq!(tool.name(), "mcp_resources");
        assert!(tool.parameters_schema().get("properties").is_some());
    }

    #[tokio::test]
    async fn read_blocks_outside_file_uri_and_allows_non_file_uri() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_str = outside.join("o.txt").to_string_lossy().into_owned();
        let outside_uri = format!(
            "fs__file:///{}",
            outside_str.trim_start_matches('/').replace('\\', "/")
        );

        let security = Arc::new(SecurityPolicy {
            workspace_dir: workspace,
            workspace_only: true,
            ..Default::default()
        });
        let tool = McpResourcesTool::new(empty_registry().await).with_security(security);

        let blocked = tool
            .execute(json!({ "action": "read", "uri": outside_uri }))
            .await
            .unwrap();
        assert!(!blocked.success);
        assert!(
            blocked
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Path blocked by security policy")),
            "expected policy block, got: {:?}",
            blocked.error
        );

        // Non-file resource URIs are not treated as local filesystem paths.
        let non_file = tool
            .execute(json!({ "action": "read", "uri": "fs__db://users/1" }))
            .await
            .unwrap();
        assert!(!non_file.success);
        assert!(
            !non_file
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Path blocked by security policy")),
            "non-file resource URI should reach registry lookup, got: {:?}",
            non_file.error
        );
    }

    #[tokio::test]
    async fn read_blocks_remote_host_file_uri_and_symlink_with_query() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("work");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("o.txt");
        std::fs::write(&outside_file, "secret").unwrap();

        let security = Arc::new(SecurityPolicy {
            workspace_dir: workspace.clone(),
            workspace_only: true,
            ..Default::default()
        });
        let tool = McpResourcesTool::new(empty_registry().await).with_security(security);

        let remote_uri = format!(
            "fs__file://otherhost/{}",
            outside_file
                .to_string_lossy()
                .trim_start_matches('/')
                .replace('\\', "/")
        );
        let blocked_remote = tool
            .execute(json!({ "action": "read", "uri": remote_uri }))
            .await
            .unwrap();
        assert!(!blocked_remote.success);
        assert!(
            blocked_remote
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Path blocked by security policy")),
            "expected remote host file URI block, got: {:?}",
            blocked_remote.error
        );

        #[cfg(unix)]
        {
            let link = workspace.join("link.txt");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            let link_uri = format!(
                "fs__file:///{}?x=1",
                link.to_string_lossy()
                    .trim_start_matches('/')
                    .replace('\\', "/")
            );
            let blocked_link = tool
                .execute(json!({ "action": "read", "uri": link_uri }))
                .await
                .unwrap();
            assert!(!blocked_link.success);
            assert!(
                blocked_link
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Path blocked by security policy")),
                "expected symlink URI with query block, got: {:?}",
                blocked_link.error
            );
        }
    }
}

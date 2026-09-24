//! MCP OAuth + per-agent MCP grant API.
//!
//! Public (unauthenticated) routes: CIMD document + authorization-code
//! callback. The authorization server fetches CIMD, and the browser redirect
//! cannot present a pairing token.
//!
//! Authenticated routes: per-agent MCP grant (`/api/agents/:alias/mcp`) and
//! OAuth login start (`/api/mcp/oauth/login`).

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use crate::api::require_auth;

#[derive(Debug, Deserialize)]
pub struct OAuthCallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

/// GET /mcp-oauth-client.json — Client ID Metadata Document (CIMD).
pub async fn handle_client_metadata(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.config.read().clone();
    let client_id = neuro_tools::mcp_oauth::client_id_for(&config);
    let redirect = neuro_tools::mcp_oauth::redirect_uri_for(&config);
    Json(neuro_tools::mcp_oauth::client_metadata_document(
        &client_id,
        &[redirect],
    ))
}

/// GET /mcp/oauth/callback — browser redirect from the authorization server.
pub async fn handle_callback(
    State(state): State<AppState>,
    Query(q): Query<OAuthCallbackQuery>,
) -> impl IntoResponse {
    if let Some(err) = q.error.as_deref() {
        let desc = q
            .error_description
            .as_deref()
            .unwrap_or("authorization failed");
        return (
            StatusCode::BAD_REQUEST,
            Html(format!(
                "<html><body><h2>Neuro MCP login failed</h2><p>{}: {}</p></body></html>",
                html_escape(err),
                html_escape(desc)
            )),
        )
            .into_response();
    }
    let (Some(code), Some(state_param)) = (q.code.as_deref(), q.state.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(
                "<html><body><h2>Neuro MCP login failed</h2><p>missing code or state</p></body></html>"
                    .to_string(),
            ),
        )
            .into_response();
    };
    let config = state.config.read().clone();
    match neuro_tools::mcp_oauth::complete_login(&config, state_param, code).await {
        Ok(server) => Html(format!(
            "<html><body><h2>Neuro MCP login complete</h2>\
             <p>Server <code>{server}</code> is authorized. Restart Neuro so agents pick up the tools.</p>\
             </body></html>"
        ))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Html(format!(
                "<html><body><h2>Neuro MCP login failed</h2><p>{}</p></body></html>",
                html_escape(&e.to_string())
            )),
        )
            .into_response(),
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[derive(Debug, Deserialize)]
pub struct AgentMcpPatch {
    pub enabled: Option<bool>,
    pub server: Option<String>,
    pub granted: Option<bool>,
}

/// GET /api/agents/:alias/mcp — configured servers + this agent's grant + OAuth.
pub async fn handle_agent_mcp_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(alias): Path<String>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let config = state.config.read().clone();
    if !config.agents.contains_key(&alias) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown agent '{alias}'") })),
        )
            .into_response();
    }
    let rows = neuro_runtime::ops::mcp_server_rows(&config, &alias).await;
    let granted = rows.iter().any(|r| r.granted);
    Json(json!({
        "alias": alias,
        "mcp_enabled": config.mcp.enabled,
        "granted": granted,
        "servers": rows,
    }))
    .into_response()
}

/// PATCH /api/agents/:alias/mcp — `{enabled}` or `{server, granted}`.
pub async fn handle_agent_mcp_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(alias): Path<String>,
    Json(body): Json<AgentMcpPatch>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let mut config = state.config.read().clone();
    if !config.agents.contains_key(&alias) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown agent '{alias}'") })),
        )
            .into_response();
    }
    let result = if let Some(enabled) = body.enabled {
        neuro_runtime::ops::set_agent_mcp_enabled(&mut config, &alias, enabled).await
    } else if let (Some(server), Some(granted)) = (body.server.as_deref(), body.granted) {
        neuro_runtime::ops::set_agent_mcp_server_grant(&mut config, &alias, server, granted).await
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "send {enabled} or {server, granted}" })),
        )
            .into_response();
    };
    if let Err(e) = result {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    *state.config.write() = config.clone();
    let rows = neuro_runtime::ops::mcp_server_rows(&config, &alias).await;
    let granted = rows.iter().any(|r| r.granted);
    Json(json!({
        "alias": alias,
        "mcp_enabled": config.mcp.enabled,
        "granted": granted,
        "servers": rows,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct McpLoginBody {
    pub server: String,
    /// When set, grant this server to the agent as part of login.
    #[serde(default)]
    pub agent: Option<String>,
}

/// POST /api/mcp/oauth/login — start OAuth; returns authorize_url.
pub async fn handle_oauth_login_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<McpLoginBody>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let mut config = state.config.read().clone();
    let agent = body
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match neuro_runtime::ops::connect_mcp_oauth(&mut config, agent, body.server.trim()).await {
        Ok(start) => {
            *state.config.write() = config;
            Json(json!({
                "server": start.server,
                "authorize_url": start.authorize_url,
                "uses_loopback": start.uses_loopback,
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

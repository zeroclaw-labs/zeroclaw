//! Per-agent MCP grant API.
//!
//! Authenticated routes: per-agent MCP grant (`/api/agents/:alias/mcp`).
//! OAuth token storage (`mcp-oauth.json`) is still honoured for custom HTTP/SSE
//! servers configured in `[[mcp.servers]]`; there is no hosted catalog entry
//! that needs a browser sign-in, so no public OAuth routes are exposed.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use crate::api::require_auth;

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
    state.publish_persisted_config(config.clone()).await;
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

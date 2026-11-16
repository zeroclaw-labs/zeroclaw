//! Operator controls: settings + restart.
//!
//! Restricted to Tailscale (and loopback) peers in addition to bearer auth.

use super::AppState;
use super::api::require_auth;
use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
};
use serde::Deserialize;
use std::net::SocketAddr;

fn require_tailscale_peer(peer: &SocketAddr) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if neuro_runtime::ops::is_ops_allowed_ip(peer.ip()) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "ops API is only reachable from Tailscale (or localhost)"
            })),
        ))
    }
}

/// GET /api/ops/settings
pub async fn handle_ops_settings_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    if let Err(e) = require_tailscale_peer(&peer) {
        return e.into_response();
    }
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let settings = neuro_runtime::ops::settings_snapshot(&config, "");
    Json(settings).into_response()
}

#[derive(Debug, Deserialize)]
pub struct OpsSettingsPatch {
    pub image_gen_enabled: Option<bool>,
    pub scheduler_enabled: Option<bool>,
    pub telegram_enabled: Option<bool>,
    pub echo_voice_transcript: Option<bool>,
    pub message_buffer_secs: Option<u64>,
    pub show_tool_calls: Option<bool>,
    pub verbose_errors: Option<bool>,
}

/// PATCH /api/ops/settings
pub async fn handle_ops_settings_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<OpsSettingsPatch>,
) -> impl IntoResponse {
    if let Err(e) = require_tailscale_peer(&peer) {
        return e.into_response();
    }
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let mut config = state.config.read().clone();

    let apply = |key: &str, enabled: Option<bool>| {
        if let Some(v) = enabled {
            let value = if v { "on" } else { "off" };
            Some((key.to_string(), value.to_string()))
        } else {
            None
        }
    };

    let mut updates = Vec::new();
    if let Some(u) = apply("image_gen", body.image_gen_enabled) {
        updates.push(u);
    }
    if let Some(u) = apply("scheduler", body.scheduler_enabled) {
        updates.push(u);
    }
    if let Some(u) = apply("telegram", body.telegram_enabled) {
        updates.push(u);
    }
    if let Some(u) = apply("voice_echo", body.echo_voice_transcript) {
        updates.push(u);
    }
    if let Some(secs) = body.message_buffer_secs {
        updates.push(("msg_buffer".to_string(), secs.to_string()));
    }
    if let Some(u) = apply("tool_calls", body.show_tool_calls) {
        updates.push(u);
    }
    if let Some(u) = apply("verbose_errors", body.verbose_errors) {
        updates.push(u);
    }

    if updates.is_empty() {
        let settings = neuro_runtime::ops::settings_snapshot(&config, "");
        return Json(settings).into_response();
    }

    for (key, value) in updates {
        if let Err(e) = neuro_runtime::ops::apply_setting(&mut config, &key, &value).await {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response();
        }
    }

    state.publish_persisted_config(config.clone()).await;
    let settings = neuro_runtime::ops::settings_snapshot(&config, "");
    Json(settings).into_response()
}

#[derive(Debug, Deserialize)]
pub struct OpsRestartBody {
    /// When true, reboot the whole host (`systemctl reboot`).
    #[serde(default)]
    pub full: bool,
}

/// POST /api/ops/restart
pub async fn handle_ops_restart(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<OpsRestartBody>,
) -> impl IntoResponse {
    if let Err(e) = require_tailscale_peer(&peer) {
        return e.into_response();
    }
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let result = if body.full {
        neuro_runtime::ops::restart_host_async()
    } else {
        neuro_runtime::ops::restart_neuro_async()
    };

    match result {
        Ok(message) => Json(serde_json::json!({
            "status": "ok",
            "full": body.full,
            "message": message,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

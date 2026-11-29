//! WebAuthn gateway API handlers for hardware key registration and authentication.
//! All endpoints require bearer token authentication (PairingGuard) and the
//! `webauthn` feature flag.

use super::AppState;
use crate::api::require_auth;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
};
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::HashMap;
use zeroclaw_runtime::security::webauthn::{
    AuthenticateCredentialResponse, AuthenticationState, RegisterCredentialResponse,
    RegistrationState, WebAuthnManager,
};

use std::time::{Duration, Instant};

const WEBAUTHN_CHALLENGE_TTL: Duration = Duration::from_secs(300);
const WEBAUTHN_MAX_PENDING: usize = 1024;

/// Shared WebAuthn state for the gateway.
pub struct WebAuthnState {
    pub manager: WebAuthnManager,
    /// Pending registration states keyed by challenge with creation timestamp.
    pub pending_registrations: Mutex<HashMap<String, (RegistrationState, Instant)>>,
    /// Pending authentication states keyed by challenge with creation timestamp.
    pub pending_authentications: Mutex<HashMap<String, (AuthenticationState, Instant)>>,
}

/// Prune expired pending challenges and reserve capacity without evicting a
/// live ceremony. Returns `Err(retry_after_secs)` when `max_pending` active
/// ceremonies are already in flight so callers can return HTTP 429.
fn insert_pending_bounded<T>(
    map: &mut HashMap<String, (T, Instant)>,
    challenge: String,
    state: T,
    now: Instant,
    max_pending: usize,
) -> Result<(), u64> {
    map.retain(|_, (_, created)| now.duration_since(*created) < WEBAUTHN_CHALLENGE_TTL);
    if map.len() >= max_pending {
        let retry_after = map
            .values()
            .map(|(_, created)| {
                WEBAUTHN_CHALLENGE_TTL
                    .as_secs()
                    .saturating_sub(now.duration_since(*created).as_secs())
            })
            .min()
            .unwrap_or(WEBAUTHN_CHALLENGE_TTL.as_secs())
            .max(1);
        return Err(retry_after);
    }
    map.insert(challenge, (state, now));
    Ok(())
}

// ── Request bodies ──────────────────────────────────────────────

#[derive(Deserialize)]
pub struct StartRegistrationBody {
    pub user_id: String,
    pub user_name: String,
}

#[derive(Deserialize)]
pub struct FinishRegistrationBody {
    pub challenge: String,
    #[serde(flatten)]
    pub response: RegisterCredentialResponse,
}

#[derive(Deserialize)]
pub struct StartAuthenticationBody {
    pub user_id: String,
}

#[derive(Deserialize)]
pub struct FinishAuthenticationBody {
    pub challenge: String,
    #[serde(flatten)]
    pub response: AuthenticateCredentialResponse,
}

#[derive(Deserialize)]
pub struct CredentialsQuery {
    pub user_id: String,
}

// ── Handlers ────────────────────────────────────────────────────

/// POST /api/webauthn/register/start
pub async fn handle_register_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<StartRegistrationBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let webauthn = match &state.webauthn {
        Some(w) => w,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "WebAuthn is not enabled"})),
            )
                .into_response();
        }
    };

    match webauthn
        .manager
        .start_registration(&body.user_id, &body.user_name)
    {
        Ok((creation, reg_state)) => {
            let now = Instant::now();
            let mut pending = webauthn.pending_registrations.lock();
            if let Err(retry_after) = insert_pending_bounded(
                &mut pending,
                reg_state.challenge.clone(),
                reg_state,
                now,
                WEBAUTHN_MAX_PENDING,
            ) {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "error": format!("Too many pending WebAuthn registrations. Try again in {retry_after}s."),
                        "retry_after": retry_after,
                    })),
                )
                    .into_response();
            }
            Json(serde_json::json!(creation)).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("{}", e)})),
        )
            .into_response(),
    }
}

/// POST /api/webauthn/register/finish
pub async fn handle_register_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<FinishRegistrationBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let webauthn = match &state.webauthn {
        Some(w) => w,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "WebAuthn is not enabled"})),
            )
                .into_response();
        }
    };

    let reg_state = {
        let now = Instant::now();
        let mut pending = webauthn.pending_registrations.lock();
        pending.retain(|_, (_, created)| now.duration_since(*created) < WEBAUTHN_CHALLENGE_TTL);
        match pending.remove(&body.challenge) {
            Some((s, _)) => s,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(
                        serde_json::json!({"error": "No pending registration for this challenge"}),
                    ),
                )
                    .into_response();
            }
        }
    };

    match webauthn
        .manager
        .finish_registration(&reg_state, &body.response)
    {
        Ok(credential) => Json(serde_json::json!({
            "credential_id": credential.credential_id,
            "label": credential.label,
            "registered_at": credential.registered_at,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("{}", e)})),
        )
            .into_response(),
    }
}

/// POST /api/webauthn/auth/start
pub async fn handle_auth_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<StartAuthenticationBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let webauthn = match &state.webauthn {
        Some(w) => w,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "WebAuthn is not enabled"})),
            )
                .into_response();
        }
    };

    match webauthn.manager.start_authentication(&body.user_id) {
        Ok((request, auth_state)) => {
            let now = Instant::now();
            let mut pending = webauthn.pending_authentications.lock();
            if let Err(retry_after) = insert_pending_bounded(
                &mut pending,
                auth_state.challenge.clone(),
                auth_state,
                now,
                WEBAUTHN_MAX_PENDING,
            ) {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "error": format!("Too many pending WebAuthn authentications. Try again in {retry_after}s."),
                        "retry_after": retry_after,
                    })),
                )
                    .into_response();
            }
            Json(serde_json::json!(request)).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("{}", e)})),
        )
            .into_response(),
    }
}

/// POST /api/webauthn/auth/finish
pub async fn handle_auth_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<FinishAuthenticationBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let webauthn = match &state.webauthn {
        Some(w) => w,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "WebAuthn is not enabled"})),
            )
                .into_response();
        }
    };

    let auth_state = {
        let now = Instant::now();
        let mut pending = webauthn.pending_authentications.lock();
        pending.retain(|_, (_, created)| now.duration_since(*created) < WEBAUTHN_CHALLENGE_TTL);
        match pending.remove(&body.challenge) {
            Some((s, _)) => s,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": "No pending authentication for this challenge"})),
                )
                    .into_response();
            }
        }
    };

    match webauthn
        .manager
        .finish_authentication(&auth_state, &body.response)
    {
        Ok(()) => Json(serde_json::json!({"status": "authenticated"})).into_response(),
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": format!("{}", e)})),
        )
            .into_response(),
    }
}

/// GET /api/webauthn/credentials?user_id=...
pub async fn handle_list_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<CredentialsQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let webauthn = match &state.webauthn {
        Some(w) => w,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "WebAuthn is not enabled"})),
            )
                .into_response();
        }
    };

    match webauthn.manager.list_credentials(&query.user_id) {
        Ok(creds) => {
            let items: Vec<serde_json::Value> = creds
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "credential_id": c.credential_id,
                        "label": c.label,
                        "registered_at": c.registered_at,
                        "sign_count": c.sign_count,
                    })
                })
                .collect();
            Json(serde_json::json!({"credentials": items})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("{}", e)})),
        )
            .into_response(),
    }
}

/// DELETE /api/webauthn/credentials/:id?user_id=...
pub async fn handle_delete_credential(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(credential_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<CredentialsQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let webauthn = match &state.webauthn {
        Some(w) => w,
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "WebAuthn is not enabled"})),
            )
                .into_response();
        }
    };

    match webauthn
        .manager
        .remove_credential(&query.user_id, &credential_id)
    {
        Ok(()) => Json(serde_json::json!({"status": "deleted"})).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("{}", e)})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_challenge_cap_preserves_live_ceremonies_and_returns_retry_after() {
        let mut map: HashMap<String, (u32, Instant)> = HashMap::new();
        let t0 = Instant::now();
        assert!(insert_pending_bounded(&mut map, "c1".into(), 1, t0, 2).is_ok());
        assert!(
            insert_pending_bounded(&mut map, "c2".into(), 2, t0 + Duration::from_secs(10), 2)
                .is_ok()
        );

        // At capacity with live ceremonies: reject with retryable delay and do NOT evict c1.
        let retry = insert_pending_bounded(
            &mut map,
            "c3".into(),
            3,
            t0 + Duration::from_secs(20),
            2,
        )
        .expect_err(
            "saturated pending challenge map must reject rather than evicting a live ceremony",
        );
        assert!(retry > 0 && retry <= WEBAUTHN_CHALLENGE_TTL.as_secs());
        assert!(map.contains_key("c1"));
        assert!(map.contains_key("c2"));
        assert!(!map.contains_key("c3"));

        // Once c1 expires, pruning frees a slot and c3 is accepted.
        let after_ttl = t0 + WEBAUTHN_CHALLENGE_TTL + Duration::from_secs(1);
        assert!(insert_pending_bounded(&mut map, "c3".into(), 3, after_ttl, 2).is_ok());
        assert!(!map.contains_key("c1"));
        assert!(map.contains_key("c2"));
        assert!(map.contains_key("c3"));
    }
}

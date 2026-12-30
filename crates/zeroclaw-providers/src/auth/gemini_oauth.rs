//! Google/Gemini OAuth2 authentication flow.

use crate::auth::dpop::{DPOP_HEADER, DpopKeyPair, extract_dpop_nonce};
use crate::auth::oauth_common::{is_structured_callback_input, parse_query_params, url_encode};
use crate::auth::profiles::TokenSet;
use anyhow::{Context, Result};
use base64::Engine;
use chrono::Utc;
use reqwest::Client;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zeroclaw_config::schema::GeminiOAuthMode;

// Re-export for external use (used by main.rs)
pub use crate::auth::oauth_common::{PkceState, generate_pkce_state};

pub const GOOGLE_OAUTH_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_OAUTH_DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
pub const GEMINI_OAUTH_REDIRECT_URI: &str = "http://localhost:1456/auth/callback";

/// Legacy Code Assist Enterprise scope (`cloud-platform`).
pub const GEMINI_CODE_ASSIST_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Legacy Code Assist Enterprise OAuth scope list (`cloud-platform`).
pub const GEMINI_OAUTH_SCOPES: &str =
    "openid profile email https://www.googleapis.com/auth/cloud-platform";

/// Official Google AI Ultra / personal OAuth 30-day pilot scope for third-party
/// coding clients targeting `POST /v1beta/interactions:createPerUserQuota`.
pub const GEMINI_PER_USER_QUOTA_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";

/// Documentation URL for Google's personal Google AI plan in other apps pilot.
pub const GEMINI_PERSONAL_PILOT_DOCS_URL: &str =
    "https://aistudio.google.com/docs/google-ai-plan-in-other-apps";

/// Full OAuth scope string for personal per-user quota sign-in.
pub const GEMINI_PER_USER_QUOTA_SCOPES: &str =
    "openid profile email https://www.googleapis.com/auth/generative-language.peruserquota";

/// Canonical OAuth scope string for a configured [`GeminiOAuthMode`].
#[must_use]
pub const fn scopes_for_oauth_mode(mode: GeminiOAuthMode) -> &'static str {
    match mode {
        GeminiOAuthMode::CodeAssist => GEMINI_OAUTH_SCOPES,
        GeminiOAuthMode::PerUserQuota => GEMINI_PER_USER_QUOTA_SCOPES,
    }
}

/// Returns `true` when an OAuth scope string includes Google's per-user quota scope.
#[must_use]
pub fn is_per_user_quota_scope(scope: Option<&str>) -> bool {
    scope.is_some_and(|s| {
        s.split_whitespace()
            .any(|item| item == GEMINI_PER_USER_QUOTA_SCOPE)
    })
}

/// Returns `true` when an OAuth scope string includes Google's Code Assist
/// Enterprise (`cloud-platform`) scope.
#[must_use]
pub fn has_code_assist_scope(scope: Option<&str>) -> bool {
    scope.is_some_and(|s| {
        s.split_whitespace()
            .any(|item| item == GEMINI_CODE_ASSIST_SCOPE)
    })
}

#[derive(Debug, Clone)]
pub struct DeviceCodeStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_url: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

pub fn build_authorize_url(client_id: &str, pkce: &PkceState) -> Result<String> {
    build_authorize_url_with_options(client_id, pkce, GEMINI_OAUTH_SCOPES, None)
}

/// Build the Google OAuth 2.0 authorization URL with explicit scopes and
/// optional RFC 9449 `dpop_jkt` key thumbprint binding.
pub fn build_authorize_url_with_options(
    client_id: &str,
    pkce: &PkceState,
    scopes: &str,
    dpop_jkt: Option<&str>,
) -> Result<String> {
    let mut params = BTreeMap::new();
    params.insert("response_type", "code");
    params.insert("client_id", client_id);
    params.insert("redirect_uri", GEMINI_OAUTH_REDIRECT_URI);
    params.insert("scope", scopes);
    params.insert("code_challenge", pkce.code_challenge.as_str());
    params.insert("code_challenge_method", "S256");
    params.insert("state", pkce.state.as_str());
    params.insert("access_type", "offline");
    params.insert("prompt", "consent");
    if let Some(jkt) = dpop_jkt.map(str::trim).filter(|j| !j.is_empty()) {
        params.insert("dpop_jkt", jkt);
    }

    let mut encoded: Vec<String> = Vec::with_capacity(params.len());
    for (k, v) in params {
        encoded.push(format!("{}={}", url_encode(k), url_encode(v)));
    }

    Ok(format!(
        "{}?{}",
        GOOGLE_OAUTH_AUTHORIZE_URL,
        encoded.join("&")
    ))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Send a form-encoded POST to a Google OAuth token endpoint, attaching a
/// signed DPoP proof when `dpop` is provided and performing one RFC 9449
/// `use_dpop_nonce` retry if the authorization server challenges with a fresh
/// `DPoP-Nonce` header.
async fn post_token_request_with_dpop(
    client: &Client,
    token_url: &str,
    form: &[(&str, &str)],
    dpop: Option<&DpopKeyPair>,
) -> Result<(reqwest::StatusCode, String)> {
    let mut nonce: Option<String> = None;
    for attempt in 0..2 {
        let mut req = client.post(token_url).form(form);
        if let Some(key) = dpop {
            let proof = key.create_proof("POST", token_url, None, nonce.as_deref())?;
            req = req.header(DPOP_HEADER, proof);
        }
        let response = req
            .send()
            .await
            .context("Failed to send Google OAuth token request")?;
        let status = response.status();
        let next_nonce = extract_dpop_nonce(response.headers());
        let body = response
            .text()
            .await
            .context("Failed to read Google OAuth token response body")?;

        if !status.is_success()
            && attempt == 0
            && dpop.is_some()
            && let Some(fresh_nonce) = next_nonce
            && serde_json::from_str::<OAuthErrorResponse>(&body)
                .is_ok_and(|err| err.error == "use_dpop_nonce")
        {
            nonce = Some(fresh_nonce);
            continue;
        }

        return Ok((status, body));
    }

    anyhow::bail!("Google OAuth token request exhausted DPoP nonce retries")
}

fn parse_token_response(
    status: reqwest::StatusCode,
    body: &str,
    dpop: Option<&DpopKeyPair>,
    error_prefix: &str,
) -> Result<TokenSet> {
    if !status.is_success() {
        if let Ok(err) = serde_json::from_str::<OAuthErrorResponse>(body) {
            anyhow::bail!(
                "{error_prefix} ({status}): {} - {}",
                err.error,
                err.error_description.unwrap_or_default()
            );
        }
        anyhow::bail!("{error_prefix} ({status}): {body}");
    }

    let token_response: TokenResponse =
        serde_json::from_str(body).context("Failed to parse token response")?;

    let expires_at = token_response
        .expires_in
        .map(|secs| Utc::now() + chrono::Duration::seconds(secs));

    let default_token_type = if dpop.is_some() { "DPoP" } else { "Bearer" };

    Ok(TokenSet {
        access_token: token_response.access_token,
        refresh_token: token_response.refresh_token,
        id_token: token_response.id_token,
        expires_at,
        token_type: token_response
            .token_type
            .or_else(|| Some(default_token_type.into())),
        scope: token_response.scope,
        dpop_private_key_pkcs8: dpop.map(DpopKeyPair::to_pkcs8_b64),
        oauth_client_id: None,
        oauth_client_secret: None,
    })
}

pub async fn exchange_code_for_tokens(
    client: &Client,
    client_id: &str,
    client_secret: &str,
    code: &str,
    pkce: &PkceState,
) -> Result<TokenSet> {
    exchange_code_for_tokens_with_options(
        client,
        GOOGLE_OAUTH_TOKEN_URL,
        client_id,
        non_empty(Some(client_secret)),
        code,
        pkce,
        None,
    )
    .await
}

/// Exchange an authorization code for tokens, supporting public PKCE Desktop
/// clients (optional `client_secret`) and RFC 9449 DPoP proof binding.
pub async fn exchange_code_for_tokens_with_options(
    client: &Client,
    token_url: &str,
    client_id: &str,
    client_secret: Option<&str>,
    code: &str,
    pkce: &PkceState,
    dpop: Option<&DpopKeyPair>,
) -> Result<TokenSet> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", GEMINI_OAUTH_REDIRECT_URI),
        ("client_id", client_id),
        ("code_verifier", &pkce.code_verifier),
    ];
    if let Some(secret) = non_empty(client_secret) {
        form.push(("client_secret", secret));
    }

    let (status, body) = post_token_request_with_dpop(client, token_url, &form, dpop).await?;
    parse_token_response(status, &body, dpop, "Google OAuth token exchange failed")
}

pub async fn refresh_access_token(
    client: &Client,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenSet> {
    refresh_access_token_with_options(
        client,
        GOOGLE_OAUTH_TOKEN_URL,
        client_id,
        non_empty(Some(client_secret)),
        refresh_token,
        None,
    )
    .await
}

/// Refresh a Google OAuth access token with optional `client_secret` and
/// optional RFC 9449 DPoP proof binding (re-attaching the same DPoP key to the
/// refreshed [`TokenSet`]).
pub async fn refresh_access_token_with_options(
    client: &Client,
    token_url: &str,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
    dpop: Option<&DpopKeyPair>,
) -> Result<TokenSet> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    if let Some(id) = non_empty(Some(client_id)) {
        form.push(("client_id", id));
    }
    if let Some(secret) = non_empty(client_secret) {
        form.push(("client_secret", secret));
    }

    let (status, body) = post_token_request_with_dpop(client, token_url, &form, dpop).await?;
    parse_token_response(status, &body, dpop, "Google OAuth refresh error")
}

pub async fn start_device_code_flow(client: &Client, client_id: &str) -> Result<DeviceCodeStart> {
    start_device_code_flow_with_scopes(client, client_id, GEMINI_OAUTH_SCOPES).await
}

pub async fn start_device_code_flow_with_scopes(
    client: &Client,
    client_id: &str,
    scopes: &str,
) -> Result<DeviceCodeStart> {
    let form = [("client_id", client_id), ("scope", scopes)];

    let response = client
        .post(GOOGLE_OAUTH_DEVICE_CODE_URL)
        .form(&form)
        .send()
        .await
        .context("Failed to start device code flow")?;

    let status = response.status();
    let body = response
        .text()
        .await
        .context("Failed to read device code response")?;

    if !status.is_success() {
        if let Ok(err) = serde_json::from_str::<OAuthErrorResponse>(&body) {
            anyhow::bail!(
                "Google device code error: {} - {}",
                err.error,
                err.error_description.unwrap_or_default()
            );
        }
        anyhow::bail!("Google device code request failed ({}): {}", status, body);
    }

    let device_response: DeviceCodeResponse =
        serde_json::from_str(&body).context("Failed to parse device code response")?;

    let user_code = device_response.user_code;
    let verification_url = device_response.verification_url;

    Ok(DeviceCodeStart {
        device_code: device_response.device_code,
        verification_uri_complete: Some(format!("{verification_url}?user_code={user_code}")),
        user_code,
        verification_uri: verification_url,
        expires_in: device_response.expires_in.unwrap_or(1800),
        interval: device_response.interval.unwrap_or(5),
    })
}

pub async fn poll_device_code_tokens(
    client: &Client,
    client_id: &str,
    client_secret: &str,
    device: &DeviceCodeStart,
) -> Result<TokenSet> {
    let deadline = std::time::Instant::now() + Duration::from_secs(device.expires_in);
    let interval = Duration::from_secs(device.interval.max(5));

    loop {
        if std::time::Instant::now() > deadline {
            anyhow::bail!("Device code expired before authorization was completed");
        }

        tokio::time::sleep(interval).await;

        let mut form: Vec<(&str, &str)> = vec![
            ("client_id", client_id),
            ("device_code", device.device_code.as_str()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ];
        if let Some(secret) = non_empty(Some(client_secret)) {
            form.push(("client_secret", secret));
        }

        let response = client
            .post(GOOGLE_OAUTH_TOKEN_URL)
            .form(&form)
            .send()
            .await
            .context("Failed to poll device code")?;

        let status = response.status();
        let body = response.text().await.unwrap_or_default();

        if status.is_success() {
            let token_response: TokenResponse =
                serde_json::from_str(&body).context("Failed to parse token response")?;

            let expires_at = token_response
                .expires_in
                .map(|secs| Utc::now() + chrono::Duration::seconds(secs));

            return Ok(TokenSet {
                access_token: token_response.access_token,
                refresh_token: token_response.refresh_token,
                id_token: token_response.id_token,
                expires_at,
                token_type: token_response.token_type.or_else(|| Some("Bearer".into())),
                scope: token_response.scope,
                dpop_private_key_pkcs8: None,
                oauth_client_id: None,
                oauth_client_secret: None,
            });
        }

        if let Ok(err) = serde_json::from_str::<OAuthErrorResponse>(&body) {
            match err.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                "access_denied" => {
                    anyhow::bail!("User denied authorization");
                }
                "expired_token" => {
                    anyhow::bail!("Device code expired");
                }
                _ => {
                    anyhow::bail!(
                        "Google OAuth error: {} - {}",
                        err.error,
                        err.error_description.unwrap_or_default()
                    );
                }
            }
        }
    }
}

/// Receive OAuth code via loopback callback OR manual stdin input.
/// If the callback server can't receive the redirect (e.g., remote/headless environment),
/// the user can paste the full callback URL or just the code.
pub async fn receive_loopback_code(expected_state: &str, timeout: Duration) -> Result<String> {
    ::zeroclaw_log::scope!(
        model_provider_type: "gemini",
        model_provider_alias: "oauth",
        => async move {
            receive_loopback_code_inner(expected_state, timeout).await
        }
    )
    .await
}

async fn receive_loopback_code_inner(expected_state: &str, timeout: Duration) -> Result<String> {
    // Try to bind to the callback port
    let listener = match TcpListener::bind("127.0.0.1:1456").await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Could not bind to localhost:1456: {e}");
            eprintln!("Falling back to manual input.");
            return receive_code_from_stdin(expected_state).await;
        }
    };

    println!("Waiting for callback at http://localhost:1456/auth/callback ...");
    println!("(Or paste the full callback URL / authorization code here if running remotely)");

    // Race between: callback arriving OR stdin input
    tokio::select! {
        accept_result = async {
            tokio::time::timeout(timeout, listener.accept()).await
        } => {
            match accept_result {
                Ok(Ok((mut stream, _))) => {
                    let mut buffer = vec![0u8; 4096];
                    let n = stream
                        .read(&mut buffer)
                        .await
                        .context("Failed to read from callback connection")?;

                    let request = String::from_utf8_lossy(&buffer[..n]);
                    let code = match parse_callback_request(&request, expected_state) {
                        Ok(code) => code,
                        Err(error) => {
                        let response = "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\n\r\n\
                             <html><body><h1>Invalid callback</h1><p>Please try again.</p></body></html>";
                        let _ = stream.write_all(response.as_bytes()).await;
                            return Err(error);
                        }
                    };

                    let response = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
                         <html><body><h1>Success!</h1><p>You can close this window and return to the terminal.</p></body></html>";
                    let _ = stream.write_all(response.as_bytes()).await;

                    Ok(code)
                }
                Ok(Err(e)) => {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "oauth_provider": "gemini",
                                "phase": "callback_accept",
                                "error": format!("{}", e),
                            })),
                        "gemini_oauth: failed to accept callback connection"
                    );
                    Err(anyhow::Error::msg(format!("Failed to accept connection: {e}")))
                }
                Err(_) => {
                    eprintln!("\nCallback timeout. Falling back to manual input.");
                    receive_code_from_stdin(expected_state).await
                }
            }
        }
        stdin_result = receive_code_from_stdin(expected_state) => {
            stdin_result
        }
    }
}

/// Read authorization code from stdin (supports full URL or raw code).
async fn receive_code_from_stdin(expected_state: &str) -> Result<String> {
    use std::io::{self, BufRead};

    let expected = expected_state.to_string();
    let input = tokio::task::spawn_blocking(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        stdin.lock().read_line(&mut line).ok();
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"oauth_provider": "gemini"})),
                "gemini_oauth: empty stdin input for OAuth code"
            );
            return Err(anyhow::Error::msg("No input received"));
        }
        parse_manual_code_input(&trimmed, &expected)
    })
    .await
    .context("Failed to read from stdin")??;

    Ok(input)
}

fn parse_callback_request(request: &str, expected_state: &str) -> Result<String> {
    let first_line = request.lines().next().unwrap_or("");
    let path = first_line.split_whitespace().nth(1).unwrap_or("");

    parse_callback_code(path, expected_state)
}

fn parse_callback_code(input: &str, expected_state: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("No OAuth code provided");
    }

    let query = trimmed.split_once('?').map_or(trimmed, |(_, query)| query);
    let params = parse_query_params(query);

    parse_callback_params(&params, expected_state)
}

fn parse_callback_params(
    params: &std::collections::BTreeMap<String, String>,
    expected_state: &str,
) -> Result<String> {
    let state = params.get("state").ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "oauth_provider": "gemini",
                    "missing": "state",
                })),
            "gemini_oauth: callback missing state parameter"
        );
        anyhow::Error::msg("No 'state' parameter in callback")
    })?;
    if state != expected_state {
        anyhow::bail!("OAuth state mismatch");
    }

    if let Some(error) = params.get("error") {
        let description = params
            .get("error_description")
            .map_or("OAuth authorization failed", String::as_str);
        anyhow::bail!("Google OAuth error: {error} - {description}");
    }

    let code = params
        .get("code")
        .filter(|code| !code.trim().is_empty())
        .ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "oauth_provider": "gemini",
                        "missing": "code",
                    })),
                "gemini_oauth: callback missing code parameter"
            );
            anyhow::Error::msg("No 'code' parameter in callback")
        })?;

    Ok(code.trim().to_string())
}

pub(super) fn parse_manual_code_input(input: &str, expected_state: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("No OAuth code provided");
    }

    let query = trimmed.split_once('?').map_or(trimmed, |(_, query)| query);
    let params = parse_query_params(query);
    if is_structured_callback_input(trimmed, "/auth/callback") {
        return parse_callback_params(&params, expected_state);
    }

    if trimmed.len() > 10 && !trimmed.contains(' ') && !trimmed.contains('&') {
        return Ok(trimmed.to_string());
    }

    anyhow::bail!("Could not parse OAuth code from input")
}

pub fn parse_code_from_redirect(input: &str, expected_state: Option<&str>) -> Result<String> {
    match expected_state {
        Some(state) => parse_callback_code(input, state),
        None => {
            let trimmed = input.trim();
            if trimmed.is_empty() {
                anyhow::bail!("No OAuth code provided");
            }
            if is_structured_callback_input(trimmed, "/auth/callback") {
                anyhow::bail!("Expected OAuth state is required for callback input");
            }
            if trimmed.len() > 10 && !trimmed.contains(' ') && !trimmed.contains('&') {
                return Ok(trimmed.to_string());
            }
            anyhow::bail!("Could not parse OAuth code from input")
        }
    }
}

/// Extract account email from Google ID token.
pub fn extract_account_email_from_id_token(id_token: &str) -> Option<String> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }

    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .ok()?;

    #[derive(Deserialize)]
    struct IdTokenPayload {
        email: Option<String>,
    }

    let payload: IdTokenPayload = serde_json::from_slice(&payload).ok()?;
    payload.email
}

/// Extract the issuing OAuth `client_id` from a Google ID token's `aud` or `azp` claim.
pub fn extract_client_id_from_id_token(id_token: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct IdTokenClientClaims {
        #[serde(default)]
        aud: Option<String>,
        #[serde(default)]
        azp: Option<String>,
    }

    let payload_b64 = id_token.split('.').nth(1)?;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let claims: IdTokenClientClaims = serde_json::from_slice(&payload).ok()?;
    claims
        .aud
        .or(claims.azp)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Validated Gemini OAuth import payload prior to optional user confirmation
/// and persistence.
pub(crate) struct ParsedGeminiImport {
    pub token_set: TokenSet,
    pub account_id: Option<String>,
    pub is_per_user_quota: bool,
    pub requires_pilot_confirmation: bool,
}

const GEMINI_IMPORT_PILOT_NOTICE: &str = concat!(
    "================================================================================\n",
    "WARNING: IMPORTING PERSONAL / PILOT GEMINI OAUTH TOKEN\n",
    "================================================================================\n",
    "This token uses Google's personal per-user quota OAuth flow (`per_user_quota` /\n",
    "DPoP) for the Google AI plan in other apps pilot:\n",
    "  https://aistudio.google.com/docs/google-ai-plan-in-other-apps\n",
    "\n",
    "Before continuing, verify that:\n",
    "  - Google restricts this pilot to listed eligible apps as well as eligible\n",
    "    accounts and allowlisted OAuth clients; ZeroClaw is not currently on\n",
    "    Google's listed eligible-apps roster.\n",
    "  - Confirming this prompt (or passing `--yes`) is only your local\n",
    "    acknowledgement and does not grant Google approval or make an unlisted\n",
    "    app eligible under Google's terms.\n",
    "  - Pilot requests draw from a separate monthly allowance under Google's\n",
    "    Unpaid Services data terms (do not route confidential enterprise code\n",
    "    through personal pilot tokens).\n",
    "================================================================================",
);

const GEMINI_IMPORT_PERSONAL_WARNING: &str = concat!(
    "================================================================================\n",
    "WARNING: IMPORTING GEMINI OAUTH TOKEN WITHOUT CODE ASSIST ENTERPRISE SCOPE\n",
    "================================================================================\n",
    "The imported file does not declare the `cloud-platform` Code Assist Enterprise\n",
    "scope. Google restricts personal Google AI plan OAuth in third-party apps to\n",
    "listed eligible apps and eligible accounts/clients under its active pilot\n",
    "(ZeroClaw is not currently on Google's listed eligible-apps roster):\n",
    "  https://aistudio.google.com/docs/google-ai-plan-in-other-apps\n",
    "\n",
    "Confirming this prompt (or passing `--yes`) does not confer vendor approval.\n",
    "Continue only if you have confirmed app, account, and OAuth client eligibility\n",
    "under Google's current terms.\n",
    "================================================================================",
);

/// Import an existing Gemini OAuth credentials JSON file (for example
/// `~/.gemini/oauth_creds.json` or an exported DPoP token set) into ZeroClaw's
/// encrypted auth profile store and mark it as the active `gemini` profile.
pub async fn import_gemini_auth_profile(
    auth_service: &super::AuthService,
    profile: &str,
    import_path: &std::path::Path,
) -> Result<()> {
    import_gemini_auth_profile_with_options(auth_service, profile, import_path, None, None).await
}

/// Import an existing Gemini OAuth credentials JSON file, using an optional
/// configured alias `fallback_client_id` when the file carries a `refresh_token`
/// without embedded `client_id` or ID token `aud`/`azp`, and an optional CLI
/// Fluent formatter for user-facing error text.
pub(crate) async fn import_gemini_auth_profile_with_options(
    auth_service: &super::AuthService,
    profile: &str,
    import_path: &std::path::Path,
    fallback_client_id: Option<&str>,
    format_cli: Option<super::CliTextFormatter<'_>>,
) -> Result<()> {
    let parsed = parse_gemini_import_file(import_path, profile, fallback_client_id, format_cli)?;
    store_parsed_gemini_import(auth_service, profile, parsed).await
}

pub(crate) async fn store_parsed_gemini_import(
    auth_service: &super::AuthService,
    profile: &str,
    parsed: ParsedGeminiImport,
) -> Result<()> {
    ::zeroclaw_log::scope!(
        model_provider_type: "gemini",
        model_provider_alias: profile,
        => async move {
            auth_service
                .store_gemini_tokens(profile, parsed.token_set, parsed.account_id, true)
                .await?;
            Ok(())
        }
    )
    .await
}

/// Options governing interactive or `--yes` confirmation when importing a
/// Gemini OAuth token file.
#[cfg(test)]
pub(crate) struct GeminiImportConfirmOptions<'a> {
    pub import_path: &'a std::path::Path,
    pub profile: &'a str,
    pub alias_is_per_user_quota: bool,
    pub assume_yes: bool,
    pub is_interactive_tty: bool,
    pub format_cli: Option<super::CliTextFormatter<'a>>,
}

struct RenderedPilotImportPrompt {
    notice: String,
    prompt: String,
    aborted: String,
    confirmation_required: String,
    read_failed: String,
    task_failed: String,
}

fn render_pilot_import_prompt(
    parsed: &ParsedGeminiImport,
    import_path: &std::path::Path,
    profile: &str,
    alias_is_per_user_quota: bool,
    format_cli: Option<super::CliTextFormatter<'_>>,
) -> RenderedPilotImportPrompt {
    let cli_msg = |key: &str, args: &[(&str, &str)], fallback: String| -> String {
        match format_cli {
            Some(fmt) => fmt(key, args, &fallback),
            None => fallback,
        }
    };
    let notice = if parsed.is_per_user_quota || alias_is_per_user_quota {
        cli_msg(
            "cli-auth-gemini-import-pilot-notice",
            &[],
            GEMINI_IMPORT_PILOT_NOTICE.to_string(),
        )
    } else {
        cli_msg(
            "cli-auth-gemini-import-personal-warning",
            &[],
            GEMINI_IMPORT_PERSONAL_WARNING.to_string(),
        )
    };
    let path_display = import_path.display().to_string();
    let confirmation_required = cli_msg(
        "cli-auth-gemini-import-confirmation-required",
        &[("profile", profile), ("path", &path_display)],
        format!(
            "Importing this personal/pilot Gemini OAuth token requires confirmation. \
             Review {GEMINI_PERSONAL_PILOT_DOCS_URL} (note: ZeroClaw is not currently on \
             Google's listed eligible-apps roster, and `--yes` does not confer vendor approval) \
             and re-run interactively or pass `--yes` \
             (`zeroclaw auth login --model-provider gemini --profile {profile} --import {path_display} --yes`)."
        ),
    );
    let prompt = cli_msg(
        "cli-auth-gemini-import-confirm-prompt",
        &[],
        "Continue importing this Gemini OAuth token? [y/N]:".to_string(),
    );
    let aborted = cli_msg(
        "cli-auth-gemini-import-aborted",
        &[],
        "Gemini OAuth import aborted; existing auth profiles were not modified.".to_string(),
    );
    let read_failed = cli_msg(
        "cli-auth-gemini-import-confirm-read-failed",
        &[],
        "Failed to read Gemini import confirmation response from stdin".to_string(),
    );
    let task_failed = cli_msg(
        "cli-auth-gemini-import-confirm-task-failed",
        &[],
        "Failed to complete Gemini import confirmation prompt".to_string(),
    );
    RenderedPilotImportPrompt {
        notice,
        prompt,
        aborted,
        confirmation_required,
        read_failed,
        task_failed,
    }
}

fn run_pilot_import_confirmation<R: std::io::BufRead, W: std::io::Write>(
    rendered: &RenderedPilotImportPrompt,
    assume_yes: bool,
    is_interactive_tty: bool,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    writeln!(writer, "{}", rendered.notice)?;

    if assume_yes {
        return Ok(());
    }

    if !is_interactive_tty {
        anyhow::bail!("{}", rendered.confirmation_required);
    }

    write!(writer, "{} ", rendered.prompt)?;
    writer.flush()?;

    let mut answer = String::new();
    reader
        .read_line(&mut answer)
        .with_context(|| rendered.read_failed.clone())?;
    let trimmed = answer.trim();
    if trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes") {
        return Ok(());
    }

    anyhow::bail!("{}", rendered.aborted)
}

/// Prompt the operator to confirm importing a personal/pilot Gemini OAuth
/// token (any token carrying `generative-language.peruserquota` / DPoP, targeting
/// a `per_user_quota` alias, or missing the Enterprise `cloud-platform` scope).
///
/// - Prints the warning/pilot notice to `writer` (`stderr`).
/// - When `assume_yes` is `true` (`--yes`), accepts immediately after printing
///   the notice.
/// - When `is_interactive_tty` is `false` and `assume_yes` is `false`, fails
///   closed with instructions to pass `--yes`.
/// - When `is_interactive_tty` is `true`, reads one line from `reader` and
///   accepts only `y` / `yes` (case-insensitive).
#[cfg(test)]
pub(crate) fn confirm_gemini_pilot_import<R: std::io::BufRead, W: std::io::Write>(
    parsed: &ParsedGeminiImport,
    opts: &GeminiImportConfirmOptions<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    if !parsed.requires_pilot_confirmation && !opts.alias_is_per_user_quota {
        return Ok(());
    }
    let rendered = render_pilot_import_prompt(
        parsed,
        opts.import_path,
        opts.profile,
        opts.alias_is_per_user_quota,
        opts.format_cli,
    );
    run_pilot_import_confirmation(
        &rendered,
        opts.assume_yes,
        opts.is_interactive_tty,
        reader,
        writer,
    )
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_INTERACTIVE_TTY: bool;
}

/// Async stdio wrapper around the Gemini pilot import confirmation check that
/// offloads interactive stdin reads onto a blocking thread so the Tokio runtime
/// is never blocked.
pub(crate) async fn confirm_gemini_pilot_import_stdio(
    parsed: &ParsedGeminiImport,
    import_path: &std::path::Path,
    profile: &str,
    alias_is_per_user_quota: bool,
    assume_yes: bool,
    format_cli: Option<super::CliTextFormatter<'_>>,
) -> Result<()> {
    if !parsed.requires_pilot_confirmation && !alias_is_per_user_quota {
        return Ok(());
    }

    #[cfg(test)]
    let is_interactive_tty = TEST_INTERACTIVE_TTY.try_with(|v| *v).unwrap_or_else(|_| {
        std::io::IsTerminal::is_terminal(&std::io::stdin())
            && std::io::IsTerminal::is_terminal(&std::io::stderr())
    });
    #[cfg(not(test))]
    let is_interactive_tty = std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stderr());
    let rendered = render_pilot_import_prompt(
        parsed,
        import_path,
        profile,
        alias_is_per_user_quota,
        format_cli,
    );

    let task_failed = rendered.task_failed.clone();
    tokio::task::spawn_blocking(move || {
        let mut stdin = std::io::stdin().lock();
        let mut stderr = std::io::stderr().lock();
        run_pilot_import_confirmation(
            &rendered,
            assume_yes,
            is_interactive_tty,
            &mut stdin,
            &mut stderr,
        )
    })
    .await
    .with_context(|| task_failed)?
}

pub(crate) fn parse_gemini_import_file(
    import_path: &std::path::Path,
    profile: &str,
    fallback_client_id: Option<&str>,
    format_cli: Option<super::CliTextFormatter<'_>>,
) -> Result<ParsedGeminiImport> {
    let cli_msg = |key: &str, args: &[(&str, &str)], fallback: String| -> String {
        match format_cli {
            Some(fmt) => fmt(key, args, &fallback),
            None => fallback,
        }
    };

    #[derive(Debug, Deserialize)]
    struct ImportedGeminiCreds {
        access_token: Option<String>,
        #[serde(default)]
        refresh_token: Option<String>,
        #[serde(default, alias = "idToken")]
        id_token: Option<String>,
        #[serde(default, alias = "clientId")]
        client_id: Option<String>,
        #[serde(default, alias = "clientSecret")]
        client_secret: Option<String>,
        #[serde(default, alias = "expiryDate")]
        expiry_date: Option<i64>,
        #[serde(default)]
        expiry: Option<String>,
        #[serde(default)]
        expires_at: Option<String>,
        #[serde(default)]
        token_type: Option<String>,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        dpop_private_key_pkcs8: Option<String>,
    }

    let path_display = import_path.display().to_string();
    let raw = std::fs::read_to_string(import_path).with_context(|| {
        cli_msg(
            "cli-auth-gemini-import-read-failed",
            &[("path", &path_display)],
            format!("Failed to read Gemini auth import file {path_display}"),
        )
    })?;
    let parsed: ImportedGeminiCreds = serde_json::from_str(&raw).with_context(|| {
        cli_msg(
            "cli-auth-gemini-import-parse-failed",
            &[("path", &path_display)],
            format!("Failed to parse Gemini auth import file {path_display}"),
        )
    })?;

    let access_token = non_empty(parsed.access_token.as_deref())
        .map(ToString::to_string)
        .ok_or_else(|| {
            anyhow::Error::msg(cli_msg(
                "cli-auth-gemini-import-missing-access-token",
                &[("path", &path_display)],
                format!("Gemini auth file {path_display} is missing a non-empty `access_token`"),
            ))
        })?;
    let refresh_token = non_empty(parsed.refresh_token.as_deref()).map(ToString::to_string);
    let id_token = non_empty(parsed.id_token.as_deref()).map(ToString::to_string);

    let oauth_client_id = non_empty(parsed.client_id.as_deref())
        .map(ToString::to_string)
        .or_else(|| {
            id_token
                .as_deref()
                .and_then(extract_client_id_from_id_token)
        });
    let oauth_client_secret = non_empty(parsed.client_secret.as_deref()).map(ToString::to_string);

    if refresh_token.is_some()
        && oauth_client_id.is_none()
        && non_empty(fallback_client_id).is_none()
    {
        anyhow::bail!(
            "{}",
            cli_msg(
                "cli-auth-gemini-import-missing-client-id",
                &[("path", &path_display), ("profile", profile)],
                format!(
                    "Gemini auth file {path_display} includes a `refresh_token` but has no `client_id` (nor ID token `aud`/`azp`), \
                     and `[providers.models.gemini.{profile}]` has no `oauth_client_id` configured. \
                     Include `client_id` in the imported file or set `providers.models.gemini.{profile}.oauth_client_id` first."
                ),
            )
        );
    }

    let dpop_private_key_pkcs8 = non_empty(parsed.dpop_private_key_pkcs8.as_deref())
        .map(|pkcs8| {
            DpopKeyPair::from_pkcs8_b64(pkcs8).with_context(|| {
                cli_msg(
                    "cli-auth-gemini-import-invalid-dpop-key",
                    &[],
                    "Invalid `dpop_private_key_pkcs8` in Gemini auth import file".to_string(),
                )
            })?;
            Ok::<_, anyhow::Error>(pkcs8.to_string())
        })
        .transpose()?;

    let explicit_token_type = non_empty(parsed.token_type.as_deref());
    if explicit_token_type.is_some_and(|tt| tt.eq_ignore_ascii_case("dpop"))
        && dpop_private_key_pkcs8.is_none()
    {
        anyhow::bail!(
            "{}",
            cli_msg(
                "cli-auth-gemini-import-missing-dpop-key",
                &[("path", &path_display)],
                format!(
                    "Gemini auth file {path_display} declares `token_type: DPoP` but is missing a non-empty `dpop_private_key_pkcs8` private key."
                ),
            )
        );
    }

    let explicit_expires_at = if let Some(ms) = parsed.expiry_date {
        let ts_str = ms.to_string();
        Some(
            chrono::DateTime::<Utc>::from_timestamp_millis(ms).ok_or_else(|| {
                anyhow::Error::msg(cli_msg(
                    "cli-auth-gemini-import-invalid-expiry-date",
                    &[("timestamp", &ts_str), ("path", &path_display)],
                    format!(
                        "Invalid `expiry_date` timestamp ({ms}) in Gemini auth import file {path_display}"
                    ),
                ))
            })?,
        )
    } else if let Some(raw_exp) =
        non_empty(parsed.expires_at.as_deref()).or_else(|| non_empty(parsed.expiry.as_deref()))
    {
        Some(
            chrono::DateTime::parse_from_rfc3339(raw_exp)
                .with_context(|| {
                    cli_msg(
                        "cli-auth-gemini-import-invalid-expiry-rfc3339",
                        &[("value", raw_exp), ("path", &path_display)],
                        format!(
                            "Invalid RFC 3339 expiry ({raw_exp}) in Gemini auth import file {path_display}"
                        ),
                    )
                })?
                .with_timezone(&Utc),
        )
    } else {
        None
    };

    // If the imported file omits expiry metadata but includes a refresh token,
    // mark the token as expired so the next credential lookup refreshes it
    // instead of treating `None` as never-expiring.
    let expires_at = match explicit_expires_at {
        Some(dt) => Some(dt),
        None if refresh_token.is_some() => Some(chrono::DateTime::<Utc>::UNIX_EPOCH),
        None => None,
    };

    let default_token_type = if dpop_private_key_pkcs8.is_some() {
        "DPoP"
    } else {
        "Bearer"
    };
    let account_id = non_empty(parsed.email.as_deref())
        .map(ToString::to_string)
        .or_else(|| {
            id_token
                .as_deref()
                .and_then(extract_account_email_from_id_token)
        });

    let token_type = explicit_token_type
        .map(ToString::to_string)
        .or_else(|| Some(default_token_type.to_string()));
    let scope = non_empty(parsed.scope.as_deref()).map(ToString::to_string);
    let is_per_user_quota = is_per_user_quota_scope(scope.as_deref())
        || dpop_private_key_pkcs8.is_some()
        || token_type
            .as_deref()
            .is_some_and(|tt| tt.eq_ignore_ascii_case("dpop"));
    let requires_pilot_confirmation = is_per_user_quota || !has_code_assist_scope(scope.as_deref());

    let token_set = TokenSet {
        access_token,
        refresh_token,
        id_token,
        expires_at,
        token_type,
        scope,
        dpop_private_key_pkcs8,
        oauth_client_id,
        oauth_client_secret,
    };

    Ok(ParsedGeminiImport {
        token_set,
        account_id,
        is_per_user_quota,
        requires_pilot_confirmation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvVarRestore {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvVarRestore {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            // SAFETY: test-only, single-threaded test runner.
            unsafe { std::env::set_var(key, value) };
            Self { key, original }
        }
    }

    impl Drop for EnvVarRestore {
        fn drop(&mut self) {
            if let Some(ref original) = self.original {
                // SAFETY: test-only, single-threaded test runner.
                unsafe { std::env::set_var(self.key, original) };
            } else {
                // SAFETY: test-only, single-threaded test runner.
                unsafe { std::env::remove_var(self.key) };
            }
        }
    }

    #[test]
    fn pkce_generates_valid_state() {
        let pkce = generate_pkce_state();
        assert!(!pkce.code_verifier.is_empty());
        assert!(!pkce.code_challenge.is_empty());
        assert!(!pkce.state.is_empty());
    }

    #[test]
    fn authorize_url_contains_required_params() {
        // Isolate environment changes so this test cannot leak into other test modules.
        let _client_id_guard = EnvVarRestore::set("GEMINI_OAUTH_CLIENT_ID", "test-client-id");
        let _client_secret_guard =
            EnvVarRestore::set("GEMINI_OAUTH_CLIENT_SECRET", "test-client-secret");

        let pkce = generate_pkce_state();
        let url =
            build_authorize_url("test-client-id", &pkce).expect("Failed to build authorize URL");
        assert!(url.contains("accounts.google.com"));
        assert!(url.contains("client_id="));
        assert!(url.contains("redirect_uri="));
        assert!(url.contains("code_challenge="));
        assert!(url.contains("access_type=offline"));
    }

    #[test]
    fn callback_redirect_requires_matching_state() {
        let url = "http://localhost:1456/auth/callback?code=4/0test&state=xyz";
        let code = parse_callback_code(url, "xyz").unwrap();
        assert_eq!(code, "4/0test");

        assert!(parse_callback_code("/auth/callback?code=4/0test", "xyz").is_err());
        assert!(parse_callback_code("4/0test", "xyz").is_err());
    }

    #[test]
    fn manual_code_input_accepts_raw_code() {
        let raw = "4/0AcvDMrC1234567890abcdef";
        let code = parse_manual_code_input(raw, "xyz").unwrap();
        assert_eq!(code, raw);
    }

    #[test]
    fn manual_callback_input_rejects_missing_or_mismatched_state() {
        assert!(parse_manual_code_input("/auth/callback?code=4/0test", "xyz").is_err());
        for input in [
            "/auth/callback?code=4/0test&state=wrong",
            "?code=4/0test&state=wrong",
            "https://example.test/other?code=4/0test&state=wrong",
        ] {
            assert!(parse_manual_code_input(input, "xyz").is_err(), "{input}");
        }
    }

    #[test]
    fn manual_callback_input_rejects_url_or_path_without_query() {
        for input in ["http://localhost:1456/auth/callback", "/auth/callback"] {
            assert!(parse_manual_code_input(input, "xyz").is_err(), "{input}");
        }
    }

    #[test]
    fn compatibility_parser_accepts_raw_code_only_without_state_expectation() {
        let raw = "4/0AcvDMrC1234567890abcdef";
        assert_eq!(parse_code_from_redirect(raw, None).unwrap(), raw);
        assert!(parse_code_from_redirect(raw, Some("xyz")).is_err());
    }

    #[test]
    fn extract_email_from_id_token() {
        // Minimal test JWT with email claim
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"test@example.com"}"#);
        let token = format!("{}.{}.signature", header, payload);

        let email = extract_account_email_from_id_token(&token);
        assert_eq!(email, Some("test@example.com".to_string()));
    }

    #[test]
    fn per_user_quota_authorize_url_includes_scope_and_dpop_jkt() {
        let pkce = generate_pkce_state();
        let dpop = DpopKeyPair::generate().unwrap();
        let url = build_authorize_url_with_options(
            "desktop-client-id",
            &pkce,
            scopes_for_oauth_mode(GeminiOAuthMode::PerUserQuota),
            Some(dpop.jkt()),
        )
        .unwrap();

        assert!(url.contains("generative-language.peruserquota"));
        assert!(url.contains(&format!("dpop_jkt={}", url_encode(dpop.jkt()))));
        assert!(is_per_user_quota_scope(Some(GEMINI_PER_USER_QUOTA_SCOPES)));
        assert!(!is_per_user_quota_scope(Some(GEMINI_OAUTH_SCOPES)));
    }

    #[tokio::test]
    async fn dpop_token_exchange_handles_use_dpop_nonce_challenge_and_public_client() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);

        struct DpopNonceResponder {
            attempts: Arc<AtomicUsize>,
        }

        impl Respond for DpopNonceResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                let body_str = String::from_utf8_lossy(&request.body);
                assert!(
                    !body_str.contains("client_secret="),
                    "public PKCE client must omit client_secret"
                );
                let proof = request
                    .headers
                    .get("dpop")
                    .expect("DPoP header required")
                    .to_str()
                    .unwrap();
                let payload_part = proof.split('.').nth(1).unwrap();
                let payload: serde_json::Value = serde_json::from_slice(
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(payload_part)
                        .unwrap(),
                )
                .unwrap();

                if n == 0 {
                    assert!(payload.get("nonce").is_none());
                    ResponseTemplate::new(400)
                        .insert_header("DPoP-Nonce", "fresh-nonce-123")
                        .set_body_json(serde_json::json!({
                            "error": "use_dpop_nonce",
                            "error_description": "Authorization server requires nonce"
                        }))
                } else {
                    assert_eq!(payload["nonce"], "fresh-nonce-123");
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "access_token": "test-dpop-bound-token",
                        "refresh_token": "test-dpop-refresh-token",
                        "token_type": "DPoP",
                        "expires_in": 3600,
                        "scope": GEMINI_PER_USER_QUOTA_SCOPES
                    }))
                }
            }
        }

        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(DpopNonceResponder {
                attempts: attempts_clone,
            })
            .mount(&server)
            .await;

        let dpop = DpopKeyPair::generate().unwrap();
        let pkce = generate_pkce_state();
        let client = Client::new();
        let token_set = exchange_code_for_tokens_with_options(
            &client,
            &format!("{}/token", server.uri()),
            "desktop-client-id",
            None,
            "test-auth-code",
            &pkce,
            Some(&dpop),
        )
        .await
        .expect("token exchange with DPoP nonce retry should succeed");

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(token_set.access_token, "test-dpop-bound-token");
        assert_eq!(token_set.token_type.as_deref(), Some("DPoP"));
        assert_eq!(
            token_set.dpop_private_key_pkcs8.as_deref(),
            Some(dpop.to_pkcs8_b64().as_str())
        );
    }

    #[tokio::test]
    async fn import_gemini_auth_profile_loads_bearer_and_dpop_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let auth_service = super::super::AuthService::new(dir.path(), true);
        let dpop = DpopKeyPair::generate().unwrap();
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"email":"ultra@example.com"}"#);
        let id_token = format!("{header}.{payload}.sig");

        let import_file = dir.path().join("gemini_oauth.json");
        std::fs::write(
            &import_file,
            serde_json::json!({
                "access_token": "test-imported-token",
                "refresh_token": "test-imported-refresh-token",
                "id_token": id_token,
                "client_id": "imported-desktop-client",
                "client_secret": "imported-client-secret",
                "expiry_date": (Utc::now() + chrono::Duration::hours(1)).timestamp_millis(),
                "scope": GEMINI_PER_USER_QUOTA_SCOPES,
                "dpop_private_key_pkcs8": dpop.to_pkcs8_b64()
            })
            .to_string(),
        )
        .unwrap();

        import_gemini_auth_profile(&auth_service, "default", &import_file)
            .await
            .expect("import should succeed");

        let creds = auth_service
            .get_valid_gemini_credentials(Some("default"), "", "")
            .await
            .unwrap()
            .expect("imported credentials should be stored");
        assert_eq!(creds.access_token, "test-imported-token");
        assert!(creds.is_per_user_quota());
        assert_eq!(
            creds.dpop_private_key_pkcs8.as_deref(),
            Some(dpop.to_pkcs8_b64().as_str())
        );
        let profile = auth_service
            .get_gemini_profile(Some("default"))
            .await
            .unwrap()
            .expect("profile should exist");
        assert_eq!(profile.account_id.as_deref(), Some("ultra@example.com"));
        let stored_tokens = profile.token_set.expect("token set");
        assert_eq!(
            stored_tokens.oauth_client_id.as_deref(),
            Some("imported-desktop-client")
        );
        assert_eq!(
            stored_tokens.oauth_client_secret.as_deref(),
            Some("imported-client-secret")
        );
    }

    #[tokio::test]
    async fn import_gemini_auth_profile_validates_expiry_and_client_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let auth_service = super::super::AuthService::new(dir.path(), true);

        // 1. Refresh token without client_id (file, id_token, or fallback) is rejected.
        let missing_client_file = dir.path().join("missing_client.json");
        std::fs::write(
            &missing_client_file,
            serde_json::json!({
                "access_token": "test-token",
                "refresh_token": "test-refresh",
            })
            .to_string(),
        )
        .unwrap();
        let err = import_gemini_auth_profile(&auth_service, "default", &missing_client_file)
            .await
            .expect_err("missing client_id with refresh_token must fail");
        assert!(err.to_string().contains("client_id"));

        // 2. Invalid RFC 3339 expiry is rejected instead of silently saved as None.
        let bad_expiry_file = dir.path().join("bad_expiry.json");
        std::fs::write(
            &bad_expiry_file,
            serde_json::json!({
                "access_token": "test-token",
                "refresh_token": "test-refresh",
                "client_id": "client-1",
                "expires_at": "not-a-timestamp",
            })
            .to_string(),
        )
        .unwrap();
        let err = import_gemini_auth_profile(&auth_service, "default", &bad_expiry_file)
            .await
            .expect_err("invalid expires_at must fail");
        assert!(err.to_string().contains("Invalid RFC 3339 expiry"));

        // 3. Unknown expiry with a refresh_token marks the token as expired so
        // the next credential lookup refreshes instead of treating it as perpetual.
        let unknown_expiry_file = dir.path().join("unknown_expiry.json");
        std::fs::write(
            &unknown_expiry_file,
            serde_json::json!({
                "access_token": "test-stale-token",
                "refresh_token": "test-refresh",
                "client_id": "client-1",
            })
            .to_string(),
        )
        .unwrap();
        import_gemini_auth_profile(&auth_service, "stale", &unknown_expiry_file)
            .await
            .expect("missing expiry with refresh_token should import as refresh-needed");
        let profile = auth_service
            .get_gemini_profile(Some("stale"))
            .await
            .unwrap()
            .expect("stale profile stored");
        let tokens = profile.token_set.expect("token set");
        assert!(
            tokens.is_expiring_within(Duration::from_secs(60)),
            "imported token with unknown expiry and refresh_token must trigger refresh"
        );
    }

    #[tokio::test]
    async fn import_gemini_auth_profile_rejects_dpop_without_private_key_and_preserves_active_profile()
     {
        let dir = tempfile::tempdir().unwrap();
        let auth_service = super::super::AuthService::new(dir.path(), true);

        // Seed an existing working active profile so we can verify rejected imports
        // never overwrite or deactivate it.
        let future_expiry = Utc::now() + chrono::Duration::hours(1);
        auth_service
            .store_gemini_tokens(
                "default",
                TokenSet {
                    access_token: "test-existing-working-token".into(),
                    refresh_token: Some("test-existing-refresh".into()),
                    id_token: None,
                    expires_at: Some(future_expiry),
                    token_type: Some("Bearer".into()),
                    scope: Some(GEMINI_OAUTH_SCOPES.into()),
                    dpop_private_key_pkcs8: None,
                    oauth_client_id: Some("existing-client".into()),
                    oauth_client_secret: None,
                },
                Some("working@example.com".into()),
                true,
            )
            .await
            .expect("seed existing profile");

        // 1. Explicit `token_type: "DPoP"` with missing `dpop_private_key_pkcs8` fails.
        let missing_key_file = dir.path().join("dpop_missing_key.json");
        std::fs::write(
            &missing_key_file,
            serde_json::json!({
                "access_token": "test-bad-dpop-token",
                "token_type": "DPoP",
                "expiry_date": future_expiry.timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();
        let err = import_gemini_auth_profile_with_options(
            &auth_service,
            "default",
            &missing_key_file,
            None,
            Some(&|key, _args, _fallback| format!("KEY:{key}")),
        )
        .await
        .expect_err("DPoP import without private key must fail");
        assert_eq!(
            err.to_string(),
            "KEY:cli-auth-gemini-import-missing-dpop-key"
        );

        // 2. Case-insensitive `token_type: "dpop"` with blank key also fails.
        let blank_key_file = dir.path().join("dpop_blank_key.json");
        std::fs::write(
            &blank_key_file,
            serde_json::json!({
                "access_token": "test-bad-dpop-token-2",
                "token_type": "dpop",
                "dpop_private_key_pkcs8": "   ",
                "expiry_date": future_expiry.timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();
        let err = import_gemini_auth_profile(&auth_service, "default", &blank_key_file)
            .await
            .expect_err("DPoP import with blank private key must fail");
        assert!(err.to_string().contains("dpop_private_key_pkcs8"));

        // Previously active profile must remain intact and active.
        let active = auth_service
            .get_valid_gemini_credentials(None, "", "")
            .await
            .unwrap()
            .expect("existing active profile must remain");
        assert_eq!(active.access_token, "test-existing-working-token");

        // 3. Ordinary Bearer import without a DPoP key still succeeds.
        let bearer_file = dir.path().join("bearer_ok.json");
        std::fs::write(
            &bearer_file,
            serde_json::json!({
                "access_token": "test-bearer-imported",
                "token_type": "Bearer",
                "expiry_date": future_expiry.timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();
        import_gemini_auth_profile(&auth_service, "bearer-alt", &bearer_file)
            .await
            .expect("ordinary Bearer import should succeed");
        let imported = auth_service
            .get_valid_gemini_credentials(Some("bearer-alt"), "", "")
            .await
            .unwrap()
            .expect("bearer profile stored");
        assert_eq!(imported.access_token, "test-bearer-imported");
        assert_eq!(imported.token_type.as_deref(), Some("Bearer"));
        assert!(imported.dpop_private_key_pkcs8.is_none());
    }

    #[test]
    fn gemini_pilot_import_confirmation_gates_personal_and_allows_enterprise() {
        let dir = tempfile::tempdir().unwrap();
        let future_expiry = Utc::now() + chrono::Duration::hours(1);

        // 1. Enterprise Code Assist (`cloud-platform`) Bearer token needs no pilot prompt.
        let enterprise_file = dir.path().join("enterprise.json");
        std::fs::write(
            &enterprise_file,
            serde_json::json!({
                "access_token": "test-enterprise-token",
                "token_type": "Bearer",
                "scope": GEMINI_OAUTH_SCOPES,
                "expiry_date": future_expiry.timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();
        let parsed_ent = parse_gemini_import_file(&enterprise_file, "work", None, None).unwrap();
        assert!(!parsed_ent.is_per_user_quota);
        assert!(!parsed_ent.requires_pilot_confirmation);

        let mut output = Vec::new();
        let mut empty_in = std::io::Cursor::new(b"" as &[u8]);
        confirm_gemini_pilot_import(
            &parsed_ent,
            &GeminiImportConfirmOptions {
                import_path: &enterprise_file,
                profile: "work",
                alias_is_per_user_quota: false,
                assume_yes: false,
                is_interactive_tty: false,
                format_cli: None,
            },
            &mut empty_in,
            &mut output,
        )
        .expect("enterprise Code Assist import should not require pilot confirmation");
        assert!(output.is_empty());

        // 2. Per-user quota DPoP token requires confirmation.
        let dpop = DpopKeyPair::generate().unwrap();
        let pilot_file = dir.path().join("pilot.json");
        std::fs::write(
            &pilot_file,
            serde_json::json!({
                "access_token": "test-pilot-token",
                "token_type": "DPoP",
                "scope": GEMINI_PER_USER_QUOTA_SCOPES,
                "dpop_private_key_pkcs8": dpop.to_pkcs8_b64(),
                "expiry_date": future_expiry.timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();
        let parsed_pilot = parse_gemini_import_file(&pilot_file, "ultra", None, None).unwrap();
        assert!(parsed_pilot.is_per_user_quota);
        assert!(parsed_pilot.requires_pilot_confirmation);

        // 2a. Non-interactive without --yes fails closed with pilot docs URL and --yes hint.
        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"" as &[u8]);
        let err = confirm_gemini_pilot_import(
            &parsed_pilot,
            &GeminiImportConfirmOptions {
                import_path: &pilot_file,
                profile: "ultra",
                alias_is_per_user_quota: true,
                assume_yes: false,
                is_interactive_tty: false,
                format_cli: None,
            },
            &mut input,
            &mut out,
        )
        .expect_err("non-interactive pilot import without --yes must fail closed");
        let notice_text = String::from_utf8(out).unwrap();
        assert!(notice_text.contains(GEMINI_PERSONAL_PILOT_DOCS_URL));
        assert!(notice_text.contains("ZeroClaw is not currently on"));
        assert!(notice_text.contains("does not grant Google approval"));
        assert!(err.to_string().contains("--yes"));
        assert!(err.to_string().contains(GEMINI_PERSONAL_PILOT_DOCS_URL));

        // 2b. Non-interactive with --yes prints notice and succeeds.
        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"" as &[u8]);
        confirm_gemini_pilot_import(
            &parsed_pilot,
            &GeminiImportConfirmOptions {
                import_path: &pilot_file,
                profile: "ultra",
                alias_is_per_user_quota: true,
                assume_yes: true,
                is_interactive_tty: false,
                format_cli: None,
            },
            &mut input,
            &mut out,
        )
        .expect("pilot import with --yes should succeed");
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains(GEMINI_PERSONAL_PILOT_DOCS_URL)
        );

        // 2c. Interactive decline ("n" or empty Enter) aborts cleanly.
        for reply in [b"n\n".as_slice(), b"\n".as_slice()] {
            let mut out = Vec::new();
            let mut input = std::io::Cursor::new(reply);
            let err = confirm_gemini_pilot_import(
                &parsed_pilot,
                &GeminiImportConfirmOptions {
                    import_path: &pilot_file,
                    profile: "ultra",
                    alias_is_per_user_quota: true,
                    assume_yes: false,
                    is_interactive_tty: true,
                    format_cli: None,
                },
                &mut input,
                &mut out,
            )
            .expect_err("declined confirmation must abort");
            assert!(err.to_string().contains("aborted"));
        }

        // 2d. Interactive acceptance ("y" / "YES") succeeds.
        for reply in [b"y\n".as_slice(), b"YES\n".as_slice()] {
            let mut out = Vec::new();
            let mut input = std::io::Cursor::new(reply);
            confirm_gemini_pilot_import(
                &parsed_pilot,
                &GeminiImportConfirmOptions {
                    import_path: &pilot_file,
                    profile: "ultra",
                    alias_is_per_user_quota: true,
                    assume_yes: false,
                    is_interactive_tty: true,
                    format_cli: None,
                },
                &mut input,
                &mut out,
            )
            .expect("accepted interactive confirmation should succeed");
        }

        // 3. Token lacking cloud-platform scope emits personal warning and requires confirmation.
        let unscoped_file = dir.path().join("unscoped.json");
        std::fs::write(
            &unscoped_file,
            serde_json::json!({
                "access_token": "test-unscoped-token",
                "token_type": "Bearer",
                "expiry_date": future_expiry.timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();
        let parsed_unscoped =
            parse_gemini_import_file(&unscoped_file, "default", None, None).unwrap();
        assert!(!parsed_unscoped.is_per_user_quota);
        assert!(parsed_unscoped.requires_pilot_confirmation);

        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"" as &[u8]);
        let err = confirm_gemini_pilot_import(
            &parsed_unscoped,
            &GeminiImportConfirmOptions {
                import_path: &unscoped_file,
                profile: "default",
                alias_is_per_user_quota: false,
                assume_yes: false,
                is_interactive_tty: false,
                format_cli: None,
            },
            &mut input,
            &mut out,
        )
        .expect_err("unscoped Gemini import without --yes must require confirmation");
        let warning_text = String::from_utf8(out).unwrap();
        assert!(warning_text.contains("cloud-platform"));
        assert!(warning_text.contains("ZeroClaw is not currently on"));
        assert!(warning_text.contains(GEMINI_PERSONAL_PILOT_DOCS_URL));
        assert!(err.to_string().contains("--yes"));

        // 4. Stdin read failure routes through Fluent key and preserves underlying cause.
        struct FailingBufReader;
        impl std::io::Read for FailingBufReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated stdin failure",
                ))
            }
        }
        impl std::io::BufRead for FailingBufReader {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated stdin failure",
                ))
            }
            fn consume(&mut self, _amt: usize) {}
        }
        let mut out = Vec::new();
        let mut failing_in = FailingBufReader;
        let err = confirm_gemini_pilot_import(
            &parsed_pilot,
            &GeminiImportConfirmOptions {
                import_path: &pilot_file,
                profile: "ultra",
                alias_is_per_user_quota: true,
                assume_yes: false,
                is_interactive_tty: true,
                format_cli: Some(&|key, _args, _fallback| format!("KEY:{key}")),
            },
            &mut failing_in,
            &mut out,
        )
        .expect_err("stdin I/O failure must propagate");
        assert_eq!(
            err.to_string(),
            "KEY:cli-auth-gemini-import-confirm-read-failed"
        );
        assert!(
            format!("{err:#}").contains("simulated stdin failure"),
            "underlying I/O cause must be preserved: {err:#}"
        );
    }
}

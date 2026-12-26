use crate::auth::oauth_common::{is_structured_callback_input, parse_query_params, url_encode};

use crate::auth::profiles::TokenSet;
use anyhow::{Context, Result};
use base64::Engine;
use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// Re-export for external use (used by main.rs)
pub use crate::auth::oauth_common::{PkceState, generate_pkce_state};

pub const OPENAI_OAUTH_ISSUER: &str = "https://auth.openai.com";
pub const OPENAI_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OPENAI_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const OPENAI_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
/// OpenAI Codex device-code initiation endpoint (`POST` JSON `{"client_id": ...}`).
pub const OPENAI_OAUTH_DEVICE_CODE_URL: &str =
    "https://auth.openai.com/api/accounts/deviceauth/usercode";
/// OpenAI Codex device-code polling endpoint (`POST` JSON `{"device_auth_id", "user_code"}`).
pub const OPENAI_OAUTH_DEVICE_TOKEN_URL: &str =
    "https://auth.openai.com/api/accounts/deviceauth/token";
/// Browser verification page where users enter the one-time Codex device code.
pub const OPENAI_OAUTH_DEVICE_VERIFICATION_URL: &str = "https://auth.openai.com/codex/device";
/// Redirect URI required when exchanging the device-flow `authorization_code` at `/oauth/token`.
pub const OPENAI_OAUTH_DEVICE_CALLBACK_URI: &str = "https://auth.openai.com/deviceauth/callback";
pub const OPENAI_OAUTH_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const OPENAI_DEVICE_CODE_DEFAULT_EXPIRES_IN_SECS: u64 = 15 * 60;
const OPENAI_DEVICE_CODE_DEFAULT_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone)]
pub struct DeviceCodeStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    pub interval: u64,
    pub message: Option<String>,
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

#[derive(Debug, Serialize)]
struct DeviceUserCodeRequest<'a> {
    client_id: &'a str,
}

#[derive(Debug, Deserialize)]
struct DeviceUserCodeResponse {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    #[serde(default, deserialize_with = "deserialize_optional_u64_or_string")]
    interval: Option<u64>,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_u64_or_string")]
    expires_in: Option<u64>,
}

#[derive(Debug, Serialize)]
struct DeviceTokenPollRequest<'a> {
    device_auth_id: &'a str,
    user_code: &'a str,
}

#[derive(Debug, Deserialize)]
struct DeviceAuthCodeSuccess {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Debug, Deserialize)]
struct DeviceAuthErrorEnvelope {
    error: DeviceAuthErrorDetail,
}

#[derive(Debug, Deserialize)]
struct DeviceAuthErrorDetail {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn deserialize_optional_u64_or_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrU64 {
        Num(u64),
        Str(String),
    }

    match Option::<StringOrU64>::deserialize(deserializer)? {
        None => Ok(None),
        Some(StringOrU64::Num(n)) => Ok(Some(n)),
        Some(StringOrU64::Str(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            trimmed
                .parse::<u64>()
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
    }
}

fn compute_device_expires_in_secs(expires_in: Option<u64>, expires_at: Option<&str>) -> u64 {
    let absolute_remaining = expires_at
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw.trim()).ok())
        .map(|expiry| {
            let remaining = expiry
                .with_timezone(&Utc)
                .signed_duration_since(Utc::now())
                .num_seconds();
            u64::try_from(remaining).unwrap_or(0)
        });
    expires_in
        .into_iter()
        .chain(absolute_remaining)
        .fold(OPENAI_DEVICE_CODE_DEFAULT_EXPIRES_IN_SECS, u64::min)
}

pub fn build_authorize_url(pkce: &PkceState) -> String {
    let mut params = BTreeMap::new();
    params.insert("response_type", "code");
    params.insert("client_id", OPENAI_OAUTH_CLIENT_ID);
    params.insert("redirect_uri", OPENAI_OAUTH_REDIRECT_URI);
    params.insert("scope", "openid profile email offline_access");
    params.insert("code_challenge", pkce.code_challenge.as_str());
    params.insert("code_challenge_method", "S256");
    params.insert("state", pkce.state.as_str());
    params.insert("codex_cli_simplified_flow", "true");
    params.insert("id_token_add_organizations", "true");

    let mut encoded: Vec<String> = Vec::with_capacity(params.len());
    for (k, v) in params {
        encoded.push(format!("{}={}", url_encode(k), url_encode(v)));
    }

    format!("{OPENAI_OAUTH_AUTHORIZE_URL}?{}", encoded.join("&"))
}

pub async fn exchange_code_for_tokens(
    client: &Client,
    code: &str,
    pkce: &PkceState,
) -> Result<TokenSet> {
    exchange_authorization_code_at(
        client,
        OPENAI_OAUTH_TOKEN_URL,
        OPENAI_OAUTH_REDIRECT_URI,
        code,
        pkce.code_verifier.as_str(),
    )
    .await
}

async fn exchange_authorization_code_at(
    client: &Client,
    token_url: &str,
    redirect_uri: &str,
    code: &str,
    code_verifier: &str,
) -> Result<TokenSet> {
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", OPENAI_OAUTH_CLIENT_ID),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];

    let response = client
        .post(token_url)
        .form(&form)
        .send()
        .await
        .context("Failed to exchange OpenAI OAuth authorization code")?;

    parse_token_response(response).await
}

pub async fn refresh_access_token(client: &Client, refresh_token: &str) -> Result<TokenSet> {
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", OPENAI_OAUTH_CLIENT_ID),
    ];

    let response = client
        .post(OPENAI_OAUTH_TOKEN_URL)
        .form(&form)
        .send()
        .await
        .context("Failed to refresh OpenAI OAuth token")?;

    parse_token_response(response).await
}

pub async fn start_device_code_flow(client: &Client) -> Result<DeviceCodeStart> {
    start_device_code_flow_at(
        client,
        OPENAI_OAUTH_DEVICE_CODE_URL,
        OPENAI_OAUTH_DEVICE_VERIFICATION_URL,
    )
    .await
}

async fn start_device_code_flow_at(
    client: &Client,
    usercode_url: &str,
    verification_uri: &str,
) -> Result<DeviceCodeStart> {
    let response = client
        .post(usercode_url)
        .json(&DeviceUserCodeRequest {
            client_id: OPENAI_OAUTH_CLIENT_ID,
        })
        .send()
        .await
        .context("Failed to start OpenAI Codex device-code flow")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let sanitized = crate::sanitize_api_error(&body);
        if status == reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!(
                "OpenAI Codex device-code login is not enabled on this endpoint ({status}): {sanitized}"
            );
        }
        anyhow::bail!("OpenAI device-code start failed ({status}): {sanitized}");
    }

    let parsed: DeviceUserCodeResponse = response
        .json()
        .await
        .context("Failed to parse OpenAI Codex device-code response")?;

    let expires_in =
        compute_device_expires_in_secs(parsed.expires_in, parsed.expires_at.as_deref());
    let interval = parsed
        .interval
        .unwrap_or(OPENAI_DEVICE_CODE_DEFAULT_INTERVAL_SECS)
        .max(1);

    Ok(DeviceCodeStart {
        device_code: parsed.device_auth_id,
        user_code: parsed.user_code,
        verification_uri: verification_uri.to_string(),
        verification_uri_complete: None,
        expires_in,
        interval,
        message: Some(format!(
            "Code expires in {} minutes. Continue only if you started this login in ZeroClaw.",
            expires_in.div_ceil(60)
        )),
    })
}

pub async fn poll_device_code_tokens(
    client: &Client,
    device: &DeviceCodeStart,
) -> Result<TokenSet> {
    poll_device_code_tokens_at(
        client,
        OPENAI_OAUTH_DEVICE_TOKEN_URL,
        OPENAI_OAUTH_TOKEN_URL,
        OPENAI_OAUTH_DEVICE_CALLBACK_URI,
        device,
    )
    .await
}

async fn poll_device_code_tokens_at(
    client: &Client,
    device_token_url: &str,
    oauth_token_url: &str,
    device_callback_uri: &str,
    device: &DeviceCodeStart,
) -> Result<TokenSet> {
    let started = Instant::now();
    let max_wait = Duration::from_secs(
        device
            .expires_in
            .min(OPENAI_DEVICE_CODE_DEFAULT_EXPIRES_IN_SECS),
    );
    let mut interval_secs = device.interval.max(1);

    loop {
        let elapsed = started.elapsed();
        if elapsed >= max_wait {
            anyhow::bail!("Device-code flow timed out before authorization completed");
        }

        let sleep_for = Duration::from_secs(interval_secs).min(max_wait - elapsed);
        tokio::time::sleep(sleep_for).await;
        let remaining = max_wait.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            anyhow::bail!("Device-code flow timed out before authorization completed");
        }

        let poll = client
            .post(device_token_url)
            .json(&DeviceTokenPollRequest {
                device_auth_id: device.device_code.as_str(),
                user_code: device.user_code.as_str(),
            })
            .send();
        let (status, body) = tokio::time::timeout(remaining, async {
            let response = poll
                .await
                .context("Failed polling OpenAI Codex device-code token endpoint")?;
            let status = response.status();
            let body = response
                .bytes()
                .await
                .context("Failed reading OpenAI Codex device-code response")?;
            anyhow::Ok((status, body))
        })
        .await
        .context("Device-code flow timed out before authorization completed")??;

        if status.is_success() {
            let code_resp: DeviceAuthCodeSuccess = serde_json::from_slice(&body)
                .context("Failed to parse OpenAI Codex device-code authorization response")?;
            return exchange_authorization_code_at(
                client,
                oauth_token_url,
                device_callback_uri,
                &code_resp.authorization_code,
                &code_resp.code_verifier,
            )
            .await;
        }

        let error = serde_json::from_slice::<DeviceAuthErrorEnvelope>(&body).ok();
        if let Some(envelope) = &error {
            match envelope.error.code.as_deref() {
                Some("deviceauth_authorization_pending" | "authorization_pending") => {
                    continue;
                }
                Some("slow_down") => {
                    interval_secs = interval_secs.saturating_add(5);
                    continue;
                }
                Some("access_denied") => {
                    anyhow::bail!("OpenAI device-code authorization was denied");
                }
                Some("expired_token" | "deviceauth_expired") => {
                    anyhow::bail!("OpenAI device-code expired");
                }
                _ => {}
            }
        }

        // OpenAI Codex's deviceauth poll endpoint returns HTTP 403 or 404 while
        // authorization is still pending. Keep polling until the deadline.
        if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND {
            continue;
        }

        let detail = error
            .and_then(|env| env.error.message.or(env.error.code))
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        anyhow::bail!(
            "OpenAI device-code polling failed ({status}): {}",
            crate::sanitize_api_error(&detail)
        );
    }
}

pub async fn receive_loopback_code(expected_state: &str, timeout: Duration) -> Result<String> {
    ::zeroclaw_log::scope!(
        model_provider_type: "openai",
        model_provider_alias: "oauth",
        => async move {
            receive_loopback_code_inner(expected_state, timeout).await
        }
    )
    .await
}

async fn receive_loopback_code_inner(expected_state: &str, timeout: Duration) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:1455")
        .await
        .context("Failed to bind callback listener at 127.0.0.1:1455")?;

    let accepted = tokio::time::timeout(timeout, listener.accept())
        .await
        .context("Timed out waiting for browser callback")?
        .context("Failed to accept callback connection")?;

    let (mut stream, _) = accepted;
    let mut buffer = vec![0_u8; 8192];
    let bytes_read = stream
        .read(&mut buffer)
        .await
        .context("Failed to read callback request")?;

    let request = String::from_utf8_lossy(&buffer[..bytes_read]);
    let first_line = request.lines().next().ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"oauth_provider": "openai"})),
            "openai_oauth: malformed callback request"
        );
        anyhow::Error::msg("Malformed callback request")
    })?;

    let path = first_line.split_whitespace().nth(1).ok_or_else(|| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"oauth_provider": "openai"})),
            "openai_oauth: callback request missing path"
        );
        anyhow::Error::msg("Callback request missing path")
    })?;

    let code = parse_callback_code(path, expected_state)?;

    let body =
        "<html><body><h2>ZeroClaw login complete</h2><p>You can close this tab.</p></body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;

    Ok(code)
}

pub(super) fn parse_manual_code_input(input: &str, expected_state: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("No OAuth code provided");
    }

    let query = if let Some((_, right)) = trimmed.split_once('?') {
        right
    } else {
        trimmed
    };

    let params = parse_query_params(query);
    if !is_structured_callback_input(trimmed, "/auth/callback") {
        return Ok(trimmed.to_string());
    }

    parse_callback_params(&params, expected_state)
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
    let state = params
        .get("state")
        .ok_or_else(|| anyhow::Error::msg("Missing OAuth state in callback"))?;
    if state != expected_state {
        anyhow::bail!("OAuth state mismatch");
    }

    if let Some(err) = params.get("error") {
        let desc = params
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| "OAuth authorization failed".to_string());
        anyhow::bail!("OpenAI OAuth error: {err} ({desc})");
    }

    if let Some(code) = params.get("code")
        && !code.trim().is_empty()
    {
        return Ok(code.trim().to_string());
    }

    anyhow::bail!("Missing OAuth code in callback")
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
            Ok(trimmed.to_string())
        }
    }
}

/// Strict variant of [`extract_account_id_from_jwt`]: only the explicit
/// `chatgpt_account_id` claims, with none of the generic `sub`/`acct`
/// fallbacks, so it can be compared against a stored account id.
pub fn extract_chatgpt_account_id_from_jwt(token: &str) -> Option<String> {
    explicit_chatgpt_account_id(&decode_jwt_claims(token)?)
}

fn decode_jwt_claims(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn explicit_chatgpt_account_id(claims: &serde_json::Value) -> Option<String> {
    // Prefer the flat chatgpt_account_id claim when present.
    if let Some(value) = claims.get("chatgpt_account_id").and_then(|v| v.as_str())
        && !value.trim().is_empty()
    {
        return Some(value.to_string());
    }

    // Real OpenAI OAuth tokens namespace custom claims under
    // https://api.openai.com/auth as a JSON object, not a flat dotted key.
    claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
}

fn explicit_account_id(claims: &serde_json::Value) -> Option<String> {
    if let Some(account) = explicit_chatgpt_account_id(claims) {
        return Some(account);
    }

    for key in [
        "account_id",
        "accountId",
        "acct",
        "https://api.openai.com/account_id",
    ] {
        if let Some(value) = claims.get(key).and_then(|v| v.as_str())
            && !value.trim().is_empty()
        {
            return Some(value.to_string());
        }
    }

    None
}

fn select_account_id(
    access: Option<&serde_json::Value>,
    identity: Option<&serde_json::Value>,
    saved: Option<&str>,
) -> Option<String> {
    access
        .and_then(explicit_account_id)
        .or_else(|| identity.and_then(explicit_account_id))
        .or_else(|| {
            saved
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            [access, identity]
                .into_iter()
                .flatten()
                .filter_map(|claims| claims.get("sub")?.as_str())
                .find(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
}

pub(super) fn account_id_for_tokens(
    access_token: &str,
    id_token: Option<&str>,
    saved: Option<&str>,
) -> Option<String> {
    let access = decode_jwt_claims(access_token);
    let identity = id_token.and_then(decode_jwt_claims);
    select_account_id(access.as_ref(), identity.as_ref(), saved)
}

/// Imported profiles may explicitly select a workspace. Older profiles could
/// also store the access-token subject before examining the identity token.
pub(crate) fn request_account_id(tokens: &TokenSet, saved: Option<&str>) -> Option<String> {
    let access = decode_jwt_claims(&tokens.access_token);
    let subject = access
        .as_ref()
        .and_then(|claims| claims.get("sub")?.as_str());
    if let Some(account) = saved.filter(|value| !value.trim().is_empty())
        && Some(account) != subject
    {
        return Some(account.to_owned());
    }
    let identity = tokens.id_token.as_deref().and_then(decode_jwt_claims);
    select_account_id(access.as_ref(), identity.as_ref(), saved)
}

pub fn extract_account_id_from_jwt(token: &str) -> Option<String> {
    account_id_for_tokens(token, None, None)
}

pub fn extract_expiry_from_jwt(token: &str) -> Option<chrono::DateTime<Utc>> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let exp = claims.get("exp").and_then(|v| v.as_i64())?;
    chrono::DateTime::<Utc>::from_timestamp(exp, 0)
}

#[derive(Debug, thiserror::Error)]
#[error(
    "OpenAI OAuth token request failed ({status}): {}",
    crate::sanitize_api_error(.body)
)]
pub(super) struct TokenRequestError {
    status: reqwest::StatusCode,
    body: String,
}

impl TokenRequestError {
    pub(super) fn refresh_token_reused(&self) -> bool {
        if self.status != reqwest::StatusCode::UNAUTHORIZED {
            return false;
        }
        let Ok(body) = serde_json::from_str::<serde_json::Value>(&self.body) else {
            return false;
        };
        let error = &body["error"];
        match error["code"].as_str() {
            Some(code) => code == "refresh_token_reused",
            None => {
                error["type"] == "invalid_request_error"
                    && error["message"]
                        == "Your refresh token has already been used to generate a new access token. Please try signing in again."
            }
        }
    }
}

async fn parse_token_response(response: reqwest::Response) -> Result<TokenSet> {
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(TokenRequestError { status, body }.into());
    }

    let token: TokenResponse = response
        .json()
        .await
        .context("Failed to parse OpenAI token response")?;

    let expires_at = token.expires_in.and_then(|seconds| {
        if seconds <= 0 {
            None
        } else {
            Some(Utc::now() + chrono::Duration::seconds(seconds))
        }
    });

    Ok(TokenSet {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        id_token: token.id_token,
        expires_at,
        token_type: token.token_type,
        scope: token.scope,
        dpop_private_key_pkcs8: None,
        oauth_client_id: None,
        oauth_client_secret: None,
    })
}

/// Import an existing OpenAI Codex auth-profile JSON (the file
/// `~/.codex/auth.json` produced by the upstream Codex CLI) into
/// ZeroClaw's auth store. Replaces the `import_openai_codex_auth_profile`
/// helper formerly in `src/main.rs`.
pub async fn import_codex_auth_profile(
    auth_service: &super::AuthService,
    profile: &str,
    import_path: &std::path::Path,
) -> anyhow::Result<()> {
    ::zeroclaw_log::scope!(
        model_provider_type: "openai",
        model_provider_alias: profile,
        => async move {
            import_codex_auth_profile_inner(auth_service, profile, import_path).await
        }
    )
    .await
}

async fn import_codex_auth_profile_inner(
    auth_service: &super::AuthService,
    profile: &str,
    import_path: &std::path::Path,
) -> anyhow::Result<()> {
    use anyhow::Context;

    #[derive(serde::Deserialize)]
    struct CodexAuthTokens {
        access_token: String,
        #[serde(default)]
        refresh_token: Option<String>,
        #[serde(default)]
        id_token: Option<String>,
        #[serde(default)]
        account_id: Option<String>,
    }

    #[derive(serde::Deserialize)]
    struct CodexAuthFile {
        tokens: CodexAuthTokens,
    }

    let raw = std::fs::read_to_string(import_path)
        .with_context(|| format!("Failed to read import file {}", import_path.display()))?;
    let imported: CodexAuthFile = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse import file {}", import_path.display()))?;
    let expires_at = extract_expiry_from_jwt(&imported.tokens.access_token);

    let token_set = crate::auth::profiles::TokenSet {
        access_token: imported.tokens.access_token,
        refresh_token: imported.tokens.refresh_token,
        id_token: imported.tokens.id_token,
        expires_at,
        token_type: Some("Bearer".to_string()),
        scope: None,
        dpop_private_key_pkcs8: None,
        oauth_client_id: None,
        oauth_client_secret: None,
    };

    let account_id = imported.tokens.account_id.or_else(|| {
        account_id_for_tokens(&token_set.access_token, token_set.id_token.as_deref(), None)
    });
    if account_id.is_none() {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            "Could not extract OpenAI account id from imported access token; \
             requests may fail until re-authentication."
        );
    }

    auth_service
        .store_openai_tokens(profile, token_set, account_id, true)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn codex_refresh_reimport_hint_only_for_a_consumed_token() {
        const USED: &str = "Your refresh token has already been used to generate a new access token. Please try signing in again.";
        for (status, body, expected_hint) in [
            (401, r#"{"error":{"code":"refresh_token_reused"}}"#.to_owned(), true),
            (401, serde_json::json!({"error":{"type":"invalid_request_error","message":USED}}).to_string(), true),
            (401, serde_json::json!({"error":{"type":"invalid_request_error","message":USED,"code":"refresh_token_revoked"}}).to_string(), false),
            (401, r#"{"error":"invalid_grant"}"#.into(), false),
            (401, "malformed response".into(), false),
            (429, r#"{"error":{"code":"refresh_token_reused"}}"#.into(), false),
        ] {
            let response = axum::http::Response::builder().status(status).body(body).unwrap();
            let error = parse_token_response(response.into()).await.unwrap_err();
            let original = error.to_string();
            assert_eq!(super::super::is_non_retryable_oauth_refresh_error(&error), status == 401);
            let error = super::super::codex_refresh_cli_error(error, &|key, args, _| {
                assert_eq!(key, "cli-auth-codex-refresh-reused");
                assert_eq!(args[0].0, "command");
                args[0].1.to_owned()
            });
            if expected_hint {
                assert_eq!(error.to_string(), "zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json");
            } else {
                assert_eq!(error.to_string(), original);
            }
        }
    }

    #[tokio::test]
    async fn incomplete_poll_response_expires_before_token_exchange() {
        use axum::{Router, body::Body, routing::post};
        use futures_util::{StreamExt, stream};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let started_response = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&started_response);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let poll_url = format!("http://{}/poll", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/poll",
            post(move || {
                let observed = Arc::clone(&observed);
                async move {
                    let first = stream::once(async move {
                        observed.store(true, Ordering::Relaxed);
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{"))
                    });
                    Body::from_stream(first.chain(stream::pending()))
                }
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let device = DeviceCodeStart {
            device_code: "fixture".into(),
            user_code: "fixture".into(),
            verification_uri: String::new(),
            verification_uri_complete: None,
            expires_in: 2,
            interval: 1,
            message: None,
        };

        let client = Client::new();
        let poll = poll_device_code_tokens_at(&client, &poll_url, "", "", &device);
        let result = tokio::time::timeout(Duration::from_secs(6), poll).await;
        server.abort();
        assert!(
            started_response.load(Ordering::Relaxed),
            "poll response body started"
        );
        let error = result
            .expect("device deadline should finish the poll")
            .unwrap_err();
        assert!(error.to_string().contains("timed out before authorization"));
    }

    #[test]
    fn device_lifetime_respects_explicit_expiry_and_local_limit() {
        let past = "2000-01-01T00:00:00Z";
        assert_eq!(compute_device_expires_in_secs(Some(0), None), 0);
        assert_eq!(compute_device_expires_in_secs(None, Some(past)), 0);
        assert_eq!(compute_device_expires_in_secs(Some(60), Some(past)), 0);
        assert_eq!(compute_device_expires_in_secs(Some(30), None), 30);
        assert_eq!(
            compute_device_expires_in_secs(Some(u64::MAX), None),
            OPENAI_DEVICE_CODE_DEFAULT_EXPIRES_IN_SECS
        );
        assert_eq!(
            compute_device_expires_in_secs(None, None),
            OPENAI_DEVICE_CODE_DEFAULT_EXPIRES_IN_SECS
        );
    }

    #[tokio::test]
    async fn expired_device_codes_never_start_a_poll() {
        let client = Client::new();
        for expires_in in [0, 1] {
            let device = DeviceCodeStart {
                device_code: String::new(),
                user_code: String::new(),
                verification_uri: String::new(),
                verification_uri_complete: None,
                expires_in,
                interval: 5,
                message: None,
            };
            // Invalid URLs make an accidental request fail distinctly without network I/O.
            let err = poll_device_code_tokens_at(&client, "", "", "", &device)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "Device-code flow timed out before authorization completed"
            );
        }
    }

    #[test]
    fn pkce_generation_is_valid() {
        let pkce = generate_pkce_state();
        assert!(pkce.code_verifier.len() >= 43);
        assert!(!pkce.code_challenge.is_empty());
        assert!(!pkce.state.is_empty());
    }

    #[test]
    fn callback_redirect_requires_matching_state() {
        let code = parse_callback_code(
            "http://127.0.0.1:1455/auth/callback?code=abc123&state=xyz",
            "xyz",
        )
        .unwrap();
        assert_eq!(code, "abc123");

        assert!(parse_callback_code("/auth/callback?code=abc123", "xyz").is_err());
        assert!(parse_callback_code("abc123", "xyz").is_err());
    }

    #[test]
    fn manual_code_input_accepts_raw_code() {
        let code = parse_manual_code_input("raw-code", "xyz").unwrap();
        assert_eq!(code, "raw-code");
    }

    #[test]
    fn manual_callback_input_rejects_missing_or_mismatched_state() {
        let missing = parse_manual_code_input("/auth/callback?code=x", "b").unwrap_err();
        assert!(missing.to_string().contains("Missing OAuth state"));

        for input in [
            "/auth/callback?code=x&state=a",
            "?code=x&state=a",
            "https://example.test/other?code=x&state=a",
        ] {
            let err = parse_manual_code_input(input, "b").unwrap_err();
            assert!(err.to_string().contains("state mismatch"), "{input}");
        }
    }

    #[test]
    fn manual_callback_input_rejects_url_or_path_without_query() {
        for input in ["http://localhost:1455/auth/callback", "/auth/callback"] {
            assert!(parse_manual_code_input(input, "xyz").is_err(), "{input}");
        }
    }

    #[test]
    fn compatibility_parser_accepts_raw_code_only_without_state_expectation() {
        assert_eq!(
            parse_code_from_redirect("raw-code", None).unwrap(),
            "raw-code"
        );
        assert!(parse_code_from_redirect("raw-code", Some("xyz")).is_err());
    }

    #[test]
    fn parse_redirect_rejects_error_without_code() {
        let err = parse_manual_code_input(
            "/auth/callback?error=access_denied&error_description=user+cancelled&state=xyz",
            "xyz",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("OpenAI OAuth error: access_denied")
        );
    }

    #[test]
    fn explicit_workspace_and_saved_account_take_precedence_over_subject() {
        let access = serde_json::json!({"sub": "subject"});
        let identity =
            serde_json::json!({"https://api.openai.com/auth": {"chatgpt_account_id": "workspace"}});
        let preferred = serde_json::json!({"account_id": "access-workspace"});
        assert_eq!(
            select_account_id(Some(&access), Some(&identity), Some("saved")).as_deref(),
            Some("workspace")
        );
        assert_eq!(
            select_account_id(Some(&access), None, Some("saved")).as_deref(),
            Some("saved")
        );
        assert_eq!(
            select_account_id(Some(&access), None, None).as_deref(),
            Some("subject")
        );
        assert_eq!(
            select_account_id(Some(&preferred), Some(&identity), None).as_deref(),
            Some("access-workspace")
        );
    }

    #[test]
    fn extract_account_id_from_jwt_payload() {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{}");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode("{\"account_id\":\"acct_123\"}");
        let token = format!("{header}.{payload}.sig");

        let account = extract_account_id_from_jwt(&token);
        assert_eq!(account.as_deref(), Some("acct_123"));
    }

    #[test]
    fn extract_account_id_from_chatgpt_account_id_claim() {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{}");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode("{\"chatgpt_account_id\":\"chatgpt_acct_456\"}");
        let token = format!("{header}.{payload}.sig");

        let account = extract_account_id_from_jwt(&token);
        assert_eq!(account.as_deref(), Some("chatgpt_acct_456"));
    }

    #[test]
    fn extract_account_id_from_nested_auth_object() {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{}");
        // https://api.openai.com/auth is an object with a chatgpt_account_id field
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode("{\"https://api.openai.com/auth\":{\"chatgpt_account_id\":\"nested_chatgpt_acct_789\"}}");
        let token = format!("{header}.{payload}.sig");

        let account = extract_account_id_from_jwt(&token);
        assert_eq!(account.as_deref(), Some("nested_chatgpt_acct_789"));
    }

    #[test]
    fn extract_account_id_prefers_chatgpt_account_id_over_generic() {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{}");
        // When both chatgpt_account_id and account_id are present, prefer chatgpt_account_id
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            "{\"chatgpt_account_id\":\"chatgpt_acct_first\",\"account_id\":\"generic_acct\"}",
        );
        let token = format!("{header}.{payload}.sig");

        let account = extract_account_id_from_jwt(&token);
        assert_eq!(account.as_deref(), Some("chatgpt_acct_first"));
    }

    #[tokio::test]
    async fn device_code_flow_uses_codex_deviceauth_endpoints_and_pkce_exchange() {
        use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Clone)]
        struct MockState {
            poll_count: Arc<AtomicUsize>,
            seen_usercode_client_id: Arc<tokio::sync::Mutex<Option<String>>>,
            seen_exchange_form: Arc<tokio::sync::Mutex<String>>,
        }

        let state = MockState {
            poll_count: Arc::new(AtomicUsize::new(0)),
            seen_usercode_client_id: Arc::new(tokio::sync::Mutex::new(None)),
            seen_exchange_form: Arc::new(tokio::sync::Mutex::new(String::new())),
        };

        let app = Router::new()
            .route(
                "/api/accounts/deviceauth/usercode",
                post(
                    |State(st): State<MockState>, Json(body): Json<serde_json::Value>| async move {
                        *st.seen_usercode_client_id.lock().await = body
                            .get("client_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let expires_at = (Utc::now() + chrono::Duration::minutes(15)).to_rfc3339();
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "device_auth_id": "deviceauth_test_123",
                                "user_code": "ABCD-1234",
                                "interval": "1",
                                "expires_at": expires_at,
                            })),
                        )
                    },
                ),
            )
            .route(
                "/api/accounts/deviceauth/token",
                post(
                    |State(st): State<MockState>, Json(body): Json<serde_json::Value>| async move {
                        assert_eq!(body["device_auth_id"], "deviceauth_test_123");
                        assert_eq!(body["user_code"], "ABCD-1234");
                        let attempt = st.poll_count.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            (
                                StatusCode::FORBIDDEN,
                                Json(serde_json::json!({
                                    "error": {
                                        "message": "Device authorization is pending. Please try again.",
                                        "type": "invalid_request_error",
                                        "code": "deviceauth_authorization_pending"
                                    }
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "authorization_code": "auth_code_xyz",
                                    "code_challenge": "challenge_abc",
                                    "code_verifier": "verifier_secret_456"
                                })),
                            )
                        }
                    },
                ),
            )
            .route(
                "/oauth/token",
                post(|State(st): State<MockState>, body: String| async move {
                    *st.seen_exchange_form.lock().await = body;
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": "tok_access_1",
                            "refresh_token": "tok_refresh_1",
                            "id_token": "tok_id_1",
                            "expires_in": 3600,
                            "token_type": "Bearer"
                        })),
                    )
                }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        let base = format!("http://{addr}");
        let device = start_device_code_flow_at(
            &client,
            &format!("{base}/api/accounts/deviceauth/usercode"),
            &format!("{base}/codex/device"),
        )
        .await
        .expect("start_device_code_flow_at should succeed");

        assert_eq!(
            state.seen_usercode_client_id.lock().await.as_deref(),
            Some(OPENAI_OAUTH_CLIENT_ID)
        );
        assert_eq!(device.device_code, "deviceauth_test_123");
        assert_eq!(device.user_code, "ABCD-1234");
        assert_eq!(device.verification_uri, format!("{base}/codex/device"));
        assert_eq!(device.interval, 1);
        assert!(device.expires_in > 0 && device.expires_in <= 15 * 60);

        let token_set = poll_device_code_tokens_at(
            &client,
            &format!("{base}/api/accounts/deviceauth/token"),
            &format!("{base}/oauth/token"),
            OPENAI_OAUTH_DEVICE_CALLBACK_URI,
            &device,
        )
        .await
        .expect("poll_device_code_tokens_at should complete after pending 403");

        assert_eq!(state.poll_count.load(Ordering::SeqCst), 2);
        assert_eq!(token_set.access_token, "tok_access_1");
        assert_eq!(token_set.refresh_token.as_deref(), Some("tok_refresh_1"));
        assert_eq!(token_set.id_token.as_deref(), Some("tok_id_1"));

        let exchange_form = state.seen_exchange_form.lock().await;
        assert!(exchange_form.contains("grant_type=authorization_code"));
        assert!(exchange_form.contains("code=auth_code_xyz"));
        assert!(exchange_form.contains("code_verifier=verifier_secret_456"));
        assert!(
            exchange_form
                .contains("redirect_uri=https%3A%2F%2Fauth.openai.com%2Fdeviceauth%2Fcallback"),
            "unexpected exchange form: {exchange_form}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn device_code_poll_propagates_terminal_errors_without_looping() {
        use axum::{Json, Router, http::StatusCode, routing::post};

        let app = Router::new().route(
            "/api/accounts/deviceauth/token",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": {
                            "code": "access_denied",
                            "message": "User denied access"
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        let device = DeviceCodeStart {
            device_code: "deviceauth_denied".into(),
            user_code: "DENY-0000".into(),
            verification_uri: OPENAI_OAUTH_DEVICE_VERIFICATION_URL.into(),
            verification_uri_complete: None,
            expires_in: 30,
            interval: 1,
            message: None,
        };
        let err = poll_device_code_tokens_at(
            &client,
            &format!("http://{addr}/api/accounts/deviceauth/token"),
            &format!("http://{addr}/oauth/token"),
            OPENAI_OAUTH_DEVICE_CALLBACK_URI,
            &device,
        )
        .await
        .expect_err("access_denied must fail immediately");
        assert!(
            err.to_string().contains("authorization was denied"),
            "unexpected error: {err}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn device_code_start_handles_numeric_interval_and_sanitizes_errors() {
        use axum::{Json, Router, http::StatusCode, routing::post};

        let app = Router::new()
            .route(
                "/ok",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "device_auth_id": "deviceauth_num",
                            "usercode": "WXYZ-5678",
                            "interval": 7,
                            "expires_in": 600
                        })),
                    )
                }),
            )
            .route(
                "/err",
                post(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        "token error sk-1234567890abcdefghijklmnop",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = zeroclaw_spawn::spawn!(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        let device = start_device_code_flow_at(
            &client,
            &format!("http://{addr}/ok"),
            OPENAI_OAUTH_DEVICE_VERIFICATION_URL,
        )
        .await
        .unwrap();
        assert_eq!(device.device_code, "deviceauth_num");
        assert_eq!(device.user_code, "WXYZ-5678");
        assert_eq!(device.interval, 7);
        assert_eq!(device.expires_in, 600);

        let err = start_device_code_flow_at(
            &client,
            &format!("http://{addr}/err"),
            OPENAI_OAUTH_DEVICE_VERIFICATION_URL,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("400"), "expected status in error: {msg}");
        assert!(
            !msg.contains("sk-1234567890abcdefghijklmnop"),
            "error body must be sanitized: {msg}"
        );

        server.abort();
    }
}

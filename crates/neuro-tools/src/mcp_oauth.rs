//! MCP OAuth 2.1 (authorization code + PKCE) for HTTP/SSE transports.
//!
//! Tokens live in `<config-dir>/mcp-oauth.json` (secret-encrypted). That file
//! is the source of truth — they are not copied into `mcp.servers.*.headers`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use neuro_config::schema::{Config, McpTransport};
use neuro_config::secrets::SecretStore;
use neuro_providers::auth::oauth_common::{generate_pkce_state, url_encode};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Loopback callback used when `mcp.oauth_public_base_url` is unset.
pub const LOOPBACK_PORT: u16 = 19847;
pub const LOOPBACK_REDIRECT: &str = "http://127.0.0.1:19847/callback";
/// Hosted CIMD listing the loopback redirect. ElevenLabs (CIMD) fetches this URL.
pub const LOOPBACK_CLIENT_ID: &str = "https://api.knopka.click/files/neuro-mcp-oauth-client.json";

/// Official ElevenLabs hosted MCP. Source of truth is the builtin catalog.
pub use neuro_config::builtin_mcp::ELEVENLABS_MCP_URL;

/// Well-known hosted (HTTP) MCP servers Neuro can attach without a prior config row.
#[derive(Debug, Clone, Copy)]
pub struct HostedMcp {
    pub name: &'static str,
    pub url: &'static str,
}

/// HTTP/OAuth builtins, derived from the catalog (no second URL table).
pub const HOSTED_MCP: &[HostedMcp] = &[HostedMcp {
    name: "elevenlabs",
    url: ELEVENLABS_MCP_URL,
}];

/// Resolve a well-known hosted MCP by config name or short alias (`eleven` → `elevenlabs`).
#[must_use]
pub fn hosted_mcp(name: &str) -> Option<HostedMcp> {
    let builtin = neuro_config::builtin_mcp::builtin_by_name(name)?;
    if !matches!(
        builtin.transport,
        neuro_config::builtin_mcp::BuiltinMcpTransport::Http
            | neuro_config::builtin_mcp::BuiltinMcpTransport::Sse
    ) {
        return None;
    }
    Some(HostedMcp {
        name: builtin.name,
        url: builtin.url?,
    })
}

const STORE_FILENAME: &str = "mcp-oauth.json";
const PENDING_FILENAME: &str = "mcp-oauth-pending.json";
const LOGIN_TTL_MINUTES: i64 = 15;
const REFRESH_SKEW_SECS: i64 = 60;

#[derive(Debug, Clone)]
pub struct McpOAuthStore {
    path: PathBuf,
    pending_path: PathBuf,
    secrets: SecretStore,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoreFile {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    servers: BTreeMap<String, PersistedTokens>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTokens {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    token_endpoint: String,
    client_id: String,
    resource: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingLogin {
    state: String,
    server: String,
    code_verifier: String,
    token_endpoint: String,
    client_id: String,
    redirect_uri: String,
    resource: String,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct McpLoginStart {
    pub server: String,
    pub authorize_url: String,
    pub redirect_uri: String,
    pub uses_loopback: bool,
    pub state: String,
}

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    resource: String,
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

impl McpOAuthStore {
    #[must_use]
    pub fn new(config_dir: &Path, encrypt: bool) -> Self {
        Self {
            path: config_dir.join(STORE_FILENAME),
            pending_path: config_dir.join(PENDING_FILENAME),
            secrets: SecretStore::new(config_dir, encrypt),
        }
    }

    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let dir = config
            .config_path
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        Self::new(&dir, config.secrets.encrypt)
    }

    #[must_use]
    pub fn from_default_location() -> Self {
        let dir = default_config_dir();
        Self::new(&dir, true)
    }

    pub async fn access_token(&self, server: &str) -> Result<Option<String>> {
        let Some(mut tokens) = self.load_tokens(server).await? else {
            return Ok(None);
        };
        if token_needs_refresh(&tokens) {
            self.refresh(&mut tokens).await?;
            self.save_tokens(server, &tokens).await?;
        }
        Ok(Some(self.secrets.decrypt(&tokens.access_token)?))
    }

    pub async fn has_tokens(&self, server: &str) -> bool {
        self.load_tokens(server).await.ok().flatten().is_some()
    }

    pub async fn logout(&self, server: &str) -> Result<bool> {
        let mut file = self.read_store().await?;
        let removed = file.servers.remove(server).is_some();
        if removed {
            self.write_store(&file).await?;
        }
        Ok(removed)
    }

    async fn load_tokens(&self, server: &str) -> Result<Option<PersistedTokens>> {
        Ok(self.read_store().await?.servers.get(server).cloned())
    }

    async fn save_tokens(&self, server: &str, tokens: &PersistedTokens) -> Result<()> {
        let mut file = self.read_store().await?;
        file.schema_version = 1;
        file.servers.insert(server.to_string(), tokens.clone());
        self.write_store(&file).await
    }

    async fn read_store(&self) -> Result<StoreFile> {
        if !self.path.exists() {
            return Ok(StoreFile::default());
        }
        let raw = tokio::fs::read_to_string(&self.path)
            .await
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        serde_json::from_str(&raw).context("invalid mcp-oauth.json")
    }

    async fn write_store(&self, file: &StoreFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let body = serde_json::to_vec_pretty(file)?;
        tokio::fs::write(&self.path, body).await?;
        Ok(())
    }

    async fn write_pending(&self, pending: &PendingLogin) -> Result<()> {
        if let Some(parent) = self.pending_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let body = serde_json::to_vec_pretty(pending)?;
        tokio::fs::write(&self.pending_path, body).await?;
        Ok(())
    }

    async fn take_pending(&self) -> Result<Option<PendingLogin>> {
        if !self.pending_path.exists() {
            return Ok(None);
        }
        let raw = tokio::fs::read_to_string(&self.pending_path).await?;
        let pending: PendingLogin = serde_json::from_str(&raw)?;
        if pending.expires_at < Utc::now() {
            let _ = tokio::fs::remove_file(&self.pending_path).await;
            return Ok(None);
        }
        Ok(Some(pending))
    }

    async fn clear_pending(&self) -> Result<()> {
        if self.pending_path.exists() {
            tokio::fs::remove_file(&self.pending_path).await?;
        }
        Ok(())
    }

    async fn refresh(&self, tokens: &mut PersistedTokens) -> Result<()> {
        let Some(refresh) = tokens.refresh_token.as_deref() else {
            bail!("MCP OAuth token expired and no refresh_token is stored");
        };
        let refresh = self.secrets.decrypt(refresh)?;
        let form = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}&resource={}",
            url_encode(&refresh),
            url_encode(&tokens.client_id),
            url_encode(&tokens.resource),
        );
        let resp = exchange_token(&tokens.token_endpoint, &form).await?;
        *tokens = persist_from_response(resp, tokens, &self.secrets)?;
        Ok(())
    }
}

fn token_needs_refresh(tokens: &PersistedTokens) -> bool {
    match tokens.expires_at {
        Some(exp) => exp <= Utc::now() + chrono::Duration::seconds(REFRESH_SKEW_SECS),
        None => false,
    }
}

fn default_config_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("NEURO_CONFIG_DIR") {
        let custom = custom.trim();
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".neuro");
    }
    PathBuf::from(".neuro")
}

/// Public origin used for CIMD + redirect, if configured.
#[must_use]
pub fn oauth_public_base(config: &Config) -> Option<String> {
    config
        .mcp
        .oauth_public_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
}

#[must_use]
pub fn client_id_for(config: &Config) -> String {
    match oauth_public_base(config) {
        Some(base) => format!("{base}/mcp-oauth-client.json"),
        None => LOOPBACK_CLIENT_ID.to_string(),
    }
}

#[must_use]
pub fn redirect_uri_for(config: &Config) -> String {
    match oauth_public_base(config) {
        Some(base) => format!("{base}/mcp/oauth/callback"),
        None => LOOPBACK_REDIRECT.to_string(),
    }
}

/// CIMD document. `client_id` MUST equal the URL this JSON is served at.
#[must_use]
pub fn client_metadata_document(client_id: &str, redirect_uris: &[String]) -> serde_json::Value {
    serde_json::json!({
        "client_id": client_id,
        "client_name": "Neuro",
        "redirect_uris": redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": "native",
    })
}

#[must_use]
pub fn parse_resource_metadata_url(www_authenticate: &str) -> Option<String> {
    let lower = www_authenticate.to_ascii_lowercase();
    let key = "resource_metadata=";
    let idx = lower.find(key)?;
    let rest = www_authenticate[idx + key.len()..].trim();
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    let end = rest
        .find('"')
        .or_else(|| rest.find([',', ' ']))
        .unwrap_or(rest.len());
    let url = rest[..end].trim();
    if url.starts_with("https://") || url.starts_with("http://") {
        Some(url.to_string())
    } else {
        None
    }
}

/// Start an OAuth login for `server_name`. Caller sends `authorize_url` to the operator.
pub async fn start_login(config: &Config, server_name: &str) -> Result<McpLoginStart> {
    let server = config.effective_mcp_server(server_name).ok_or_else(|| {
        let hosted = HOSTED_MCP
            .iter()
            .map(|h| h.name)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::Error::msg(format!(
            "unknown MCP server '{server_name}'. Hosted (auto): {hosted}"
        ))
    })?;
    if !matches!(server.transport, McpTransport::Http | McpTransport::Sse) {
        bail!("MCP server '{server_name}' is not http/sse; OAuth applies to hosted MCP only");
    }
    let mcp_url = server
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::Error::msg(format!("MCP server '{server_name}' has no url")))?;

    let client = reqwest::Client::new();
    let probe = client
        .post(mcp_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .send()
        .await
        .context("MCP OAuth probe failed")?;
    let meta_url = probe
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_resource_metadata_url)
        .unwrap_or_else(|| well_known_resource_url(mcp_url));

    let prm: ProtectedResourceMetadata = client
        .get(&meta_url)
        .send()
        .await
        .context("failed to fetch OAuth protected resource metadata")?
        .error_for_status()
        .context("protected resource metadata HTTP error")?
        .json()
        .await
        .context("invalid protected resource metadata")?;
    let issuer = prm.authorization_servers.first().cloned().ok_or_else(|| {
        anyhow::Error::msg("protected resource metadata has no authorization_servers")
    })?;
    let as_meta_url = authorization_server_metadata_url(&issuer);
    let as_meta: AuthorizationServerMetadata = client
        .get(&as_meta_url)
        .send()
        .await
        .context("failed to fetch authorization server metadata")?
        .error_for_status()
        .context("authorization server metadata HTTP error")?
        .json()
        .await
        .context("invalid authorization server metadata")?;

    let pkce = generate_pkce_state();
    let state = pkce.state.clone();
    let client_id = client_id_for(config);
    let redirect_uri = redirect_uri_for(config);
    let resource = prm.resource.trim_end_matches('/').to_string();
    let scope = prm.scopes_supported.join(" ");
    let mut url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
        as_meta.authorization_endpoint,
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(&pkce.state),
        url_encode(&pkce.code_challenge),
        url_encode(&resource),
    );
    if !scope.is_empty() {
        url.push_str("&scope=");
        url.push_str(&url_encode(&scope));
    }

    let canonical_name = server.name.clone();
    let store = McpOAuthStore::from_config(config);
    store
        .write_pending(&PendingLogin {
            state: pkce.state,
            server: canonical_name.clone(),
            code_verifier: pkce.code_verifier,
            token_endpoint: as_meta.token_endpoint,
            client_id,
            redirect_uri: redirect_uri.clone(),
            resource,
            expires_at: Utc::now() + chrono::Duration::minutes(LOGIN_TTL_MINUTES),
        })
        .await?;

    Ok(McpLoginStart {
        server: canonical_name,
        authorize_url: url,
        redirect_uri: redirect_uri.clone(),
        uses_loopback: oauth_public_base(config).is_none(),
        state,
    })
}

/// Finish login after the authorization server redirects with `code` + `state`.
pub async fn complete_login(config: &Config, state: &str, code: &str) -> Result<String> {
    let store = McpOAuthStore::from_config(config);
    let pending = store
        .take_pending()
        .await?
        .ok_or_else(|| anyhow::Error::msg("no pending MCP OAuth login"))?;
    if pending.state != state {
        bail!("MCP OAuth state mismatch");
    }
    let form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}&resource={}",
        url_encode(code),
        url_encode(&pending.redirect_uri),
        url_encode(&pending.client_id),
        url_encode(&pending.code_verifier),
        url_encode(&pending.resource),
    );
    let resp = exchange_token(&pending.token_endpoint, &form).await?;
    let tokens = persist_from_response(
        resp,
        &PersistedTokens {
            access_token: String::new(),
            refresh_token: None,
            expires_at: None,
            token_endpoint: pending.token_endpoint,
            client_id: pending.client_id,
            resource: pending.resource,
        },
        &store.secrets,
    )?;
    store.save_tokens(&pending.server, &tokens).await?;
    store.clear_pending().await?;
    Ok(pending.server)
}

/// Bind loopback and wait for the browser redirect, then complete login.
pub async fn wait_loopback_and_complete(
    config: &Config,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    let listener = TcpListener::bind(("127.0.0.1", LOOPBACK_PORT))
        .await
        .with_context(|| {
            format!("failed to bind MCP OAuth callback on 127.0.0.1:{LOOPBACK_PORT}")
        })?;
    let accepted = tokio::time::timeout(timeout, listener.accept())
        .await
        .context("timed out waiting for MCP OAuth browser callback")?
        .context("failed to accept MCP OAuth callback")?;
    let (mut stream, _) = accepted;
    let mut buffer = vec![0_u8; 8192];
    let n = stream.read(&mut buffer).await.context("read callback")?;
    let request = String::from_utf8_lossy(&buffer[..n]);
    let path = request
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or_else(|| anyhow::Error::msg("malformed MCP OAuth callback request"))?;
    let (code, state) = parse_callback_query(path)?;
    if state != expected_state {
        let body = "<html><body><h2>Neuro MCP login failed</h2><p>state mismatch</p></body></html>";
        let _ = write_http_ok(&mut stream, body).await;
        bail!("MCP OAuth state mismatch");
    }
    match complete_login(config, &state, &code).await {
        Ok(server) => {
            let body = "<html><body><h2>Neuro MCP login complete</h2><p>You can close this tab.</p></body></html>";
            let _ = write_http_ok(&mut stream, body).await;
            Ok(server)
        }
        Err(e) => {
            let body = format!(
                "<html><body><h2>Neuro MCP login failed</h2><p>{}</p></body></html>",
                html_escape(&e.to_string())
            );
            let _ = write_http_ok(&mut stream, &body).await;
            Err(e)
        }
    }
}

pub fn parse_callback_query(path: &str) -> Result<(String, String)> {
    let query = path.split_once('?').map_or("", |(_, q)| q);
    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let v = urlencoding::decode(v)
            .unwrap_or(std::borrow::Cow::Borrowed(v))
            .into_owned();
        match k {
            "code" => code = Some(v),
            "state" => state = Some(v),
            "error" => error = Some(v),
            "error_description" => error_description = Some(v),
            _ => {}
        }
    }
    if let Some(err) = error {
        let desc = error_description.unwrap_or_else(|| "authorization failed".into());
        bail!("{err}: {desc}");
    }
    let code = code
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::Error::msg("MCP OAuth callback missing code"))?;
    let state = state
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::Error::msg("MCP OAuth callback missing state"))?;
    Ok((code, state))
}

async fn write_http_ok(stream: &mut tokio::net::TcpStream, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn well_known_resource_url(mcp_url: &str) -> String {
    let parsed = reqwest::Url::parse(mcp_url).ok();
    match parsed {
        Some(u) => format!(
            "{}://{}/.well-known/oauth-protected-resource",
            u.scheme(),
            u.host_str().unwrap_or_default()
        ),
        None => format!("{mcp_url}/.well-known/oauth-protected-resource"),
    }
}

fn authorization_server_metadata_url(issuer: &str) -> String {
    let issuer = issuer.trim_end_matches('/');
    format!("{issuer}/.well-known/oauth-authorization-server")
}

async fn exchange_token(token_endpoint: &str, form: &str) -> Result<TokenResponse> {
    let resp = reqwest::Client::new()
        .post(token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form.to_string())
        .send()
        .await
        .context("MCP OAuth token request failed")?;
    let status = resp.status();
    let parsed: TokenResponse = resp.json().await.context("invalid token response")?;
    if let Some(err) = parsed.error {
        let desc = parsed
            .error_description
            .unwrap_or_else(|| "token error".into());
        bail!("MCP OAuth token error ({status}): {err}: {desc}");
    }
    if !status.is_success() {
        bail!("MCP OAuth token HTTP {status}");
    }
    if parsed.access_token.is_empty() {
        bail!("MCP OAuth token response missing access_token");
    }
    Ok(parsed)
}

fn persist_from_response(
    resp: TokenResponse,
    previous: &PersistedTokens,
    secrets: &SecretStore,
) -> Result<PersistedTokens> {
    let refresh = resp.refresh_token.or_else(|| {
        previous
            .refresh_token
            .as_ref()
            .and_then(|t| secrets.decrypt(t).ok())
    });
    Ok(PersistedTokens {
        access_token: secrets.encrypt(&resp.access_token)?,
        refresh_token: refresh.as_deref().map(|t| secrets.encrypt(t)).transpose()?,
        expires_at: resp
            .expires_in
            .map(|secs| Utc::now() + chrono::Duration::seconds(secs)),
        token_endpoint: previous.token_endpoint.clone(),
        client_id: previous.client_id.clone(),
        resource: previous.resource.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_elevenlabs_www_authenticate() {
        let h = r#"Bearer resource_metadata="https://api.us.elevenlabs.io/.well-known/oauth-protected-resource""#;
        assert_eq!(
            parse_resource_metadata_url(h).as_deref(),
            Some("https://api.us.elevenlabs.io/.well-known/oauth-protected-resource")
        );
    }

    #[test]
    fn parse_callback_extracts_code_and_state() {
        let (code, state) =
            parse_callback_query("/mcp/oauth/callback?code=abc%2Fde&state=xyz").unwrap();
        assert_eq!(code, "abc/de");
        assert_eq!(state, "xyz");
    }

    #[test]
    fn parse_callback_surfaces_error() {
        let err = parse_callback_query("/cb?error=access_denied&error_description=nope")
            .unwrap_err()
            .to_string();
        assert!(err.contains("access_denied"));
        assert!(err.contains("nope"));
    }

    #[test]
    fn cimd_client_id_matches_document_url() {
        let id = "https://example.com/mcp-oauth-client.json";
        let doc = client_metadata_document(id, &[LOOPBACK_REDIRECT.to_string()]);
        assert_eq!(doc["client_id"], id);
        assert_eq!(doc["token_endpoint_auth_method"], "none");
    }

    #[test]
    fn as_metadata_url_strips_slash() {
        assert_eq!(
            authorization_server_metadata_url("https://api.us.elevenlabs.io/"),
            "https://api.us.elevenlabs.io/.well-known/oauth-authorization-server"
        );
    }

    #[test]
    fn well_known_resource_url_uses_origin() {
        assert_eq!(
            well_known_resource_url(ELEVENLABS_MCP_URL),
            "https://api.elevenlabs.io/.well-known/oauth-protected-resource"
        );
    }

    #[test]
    fn hosted_mcp_resolves_elevenlabs_aliases() {
        let spec = hosted_mcp("elevenlabs").expect("elevenlabs");
        assert_eq!(spec.name, "elevenlabs");
        assert_eq!(spec.url, ELEVENLABS_MCP_URL);
        assert_eq!(hosted_mcp("Eleven").unwrap().name, "elevenlabs");
        assert!(hosted_mcp("nope").is_none());
    }
}

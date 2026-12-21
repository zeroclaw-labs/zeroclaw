use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::{Mutex as StdMutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::header::HeaderValue;
use reqwest::{Client, Response, Url};
use serde::Deserialize;
use tokio::sync::Mutex;
use zeroclaw_config::schema::AzureOpenAiAuthMethod;

const RESOURCE: &str = "https://cognitiveservices.azure.com";
const SCOPE: &str = "https://cognitiveservices.azure.com/.default";
const IMDS: &str = "http://169.254.169.254/metadata/identity/oauth2/token";
const SERVICE: &str = "model_provider.azure_openai";
const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);
const MANAGED_TOKEN_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_RETRY_SECONDS: i64 = 5;
// A token response is a few KB of JSON; a body past this is not one.
const MAX_TOKEN_RESPONSE_BYTES: u64 = 256 * 1024;

pub(super) struct AccessToken {
    header: HeaderValue,
    expires_at: i64,
    refresh_at: i64,
}

impl AccessToken {
    pub(super) fn new(token: &str, expires_at: i64) -> Result<Self> {
        let now = Utc::now().timestamp();
        ensure!(expires_at > now, "Azure returned an expired access token");
        ensure!(
            !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Azure returned an invalid access token"
        );
        let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::Error::msg("Azure returned an invalid access token"))?;
        header.set_sensitive(true);
        // IMDS can return the same token during the early-refresh window.
        let remaining = expires_at - now;
        let refresh_at = if remaining > 300 {
            expires_at - 300
        } else {
            now + (remaining / 2).clamp(1, 60)
        };
        Ok(Self {
            header,
            expires_at,
            refresh_at,
        })
    }
}

#[async_trait]
pub(super) trait TokenSource: Send + Sync {
    async fn fetch(&self) -> Result<AccessToken>;
}

pub(super) struct TokenCache {
    alias: String,
    source: Box<dyn TokenSource>,
    cached: StdMutex<Option<AccessToken>>,
    // One fetch at a time. Callers whose cached token has not expired never wait on it.
    refresh: Mutex<()>,
}

impl TokenCache {
    pub(super) fn new(alias: &str, source: Box<dyn TokenSource>) -> Self {
        Self {
            alias: alias.to_string(),
            source,
            cached: StdMutex::new(None),
            refresh: Mutex::new(()),
        }
    }

    fn cached(&self) -> MutexGuard<'_, Option<AccessToken>> {
        self.cached.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cached_header(&self, usable: impl Fn(&AccessToken, i64) -> bool) -> Option<HeaderValue> {
        let now = Utc::now().timestamp();
        self.cached()
            .as_ref()
            .filter(|token| usable(token, now))
            .map(|token| token.header.clone())
    }

    pub(super) async fn header(&self) -> Result<HeaderValue> {
        let fresh = |token: &AccessToken, now: i64| now < token.refresh_at.min(token.expires_at);
        if let Some(header) = self.cached_header(fresh) {
            return Ok(header);
        }
        let _refresh = match self.refresh.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                if let Some(header) = self.cached_header(|token, now| now < token.expires_at) {
                    return Ok(header);
                }
                self.refresh.lock().await
            }
        };
        // The refresh that held the lock may have stored a token already.
        if let Some(header) = self.cached_header(fresh) {
            return Ok(header);
        }
        match self.source.fetch().await {
            Ok(token) => {
                let header = token.header.clone();
                *self.cached() = Some(token);
                Ok(header)
            }
            Err(error) => {
                let now = Utc::now().timestamp();
                let mut cached = self.cached();
                if let Some(token) = cached.as_mut()
                    && now < token.expires_at
                    && transient_token_error(&error)
                {
                    token.refresh_at = (now + REFRESH_RETRY_SECONDS).min(token.expires_at);
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Retry)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"alias": &self.alias})),
                        "Azure token refresh failed transiently, using cached token"
                    );
                    return Ok(token.header.clone());
                }
                Err(error)
            }
        }
    }

    /// Drops the cached token if it is still the one Azure rejected, so a token
    /// revoked before its expiry is not reused. A newer token is kept.
    pub(super) fn invalidate(&self, rejected: &HeaderValue) {
        let mut cached = self.cached();
        if cached
            .as_ref()
            .is_some_and(|token| token.header == *rejected)
        {
            *cached = None;
        }
    }
}

fn transient_token_error(error: &anyhow::Error) -> bool {
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        return error.is_timeout()
            || error.is_connect()
            || error
                .status()
                .is_some_and(|status| retryable_status(status.as_u16()));
    }
    error.is::<tokio::time::error::Elapsed>()
        || error
            .downcast_ref::<crate::reliable::ProviderHttpError>()
            .is_some_and(|error| retryable_status(error.status()))
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 404 | 410 | 429 | 500..=599)
}

pub(super) enum Identity {
    Managed(Option<String>),
    Workload,
    Cli,
}

impl Identity {
    pub(super) fn for_alias(
        method: AzureOpenAiAuthMethod,
        managed_client_id: Option<&str>,
    ) -> Option<Self> {
        match method {
            AzureOpenAiAuthMethod::ApiKey => None,
            AzureOpenAiAuthMethod::ManagedIdentity => Some(Self::Managed(
                managed_client_id.map(str::trim).map(str::to_owned),
            )),
            AzureOpenAiAuthMethod::WorkloadIdentity => Some(Self::Workload),
            AzureOpenAiAuthMethod::AzureCli => Some(Self::Cli),
        }
    }
}

#[async_trait]
impl TokenSource for Identity {
    async fn fetch(&self) -> Result<AccessToken> {
        match self {
            Self::Managed(client_id) => {
                let endpoint = identity_env("IDENTITY_ENDPOINT")?;
                let header = identity_env("IDENTITY_HEADER")?;
                match (endpoint.as_deref(), header.as_deref()) {
                    (Some(endpoint), Some(header)) => {
                        let mut header = HeaderValue::from_str(header)
                            .map_err(|_| anyhow::Error::msg("Invalid IDENTITY_HEADER"))?;
                        header.set_sensitive(true);
                        managed_token(
                            endpoint,
                            "2019-08-01",
                            ("X-IDENTITY-HEADER", header),
                            client_id.as_deref(),
                            MANAGED_TOKEN_TIMEOUT,
                        )
                        .await
                    }
                    (None, None) => {
                        managed_token(
                            IMDS,
                            "2018-02-01",
                            ("Metadata", HeaderValue::from_static("true")),
                            client_id.as_deref(),
                            MANAGED_TOKEN_TIMEOUT,
                        )
                        .await
                    }
                    _ => bail!(
                        "Set both IDENTITY_ENDPOINT and IDENTITY_HEADER for Azure App Service identity"
                    ),
                }
            }
            Self::Workload => {
                let authority = identity_env("AZURE_AUTHORITY_HOST")?;
                let tenant = required_identity_env("AZURE_TENANT_ID")?;
                let client_id = required_identity_env("AZURE_CLIENT_ID")?;
                let token_file = required_identity_env("AZURE_FEDERATED_TOKEN_FILE")?;
                let url = workload_url(authority.as_deref(), &tenant)?;
                let client = zeroclaw_config::schema::try_apply_runtime_proxy_to_builder(
                    token_client().https_only(true),
                    SERVICE,
                )?
                .build()
                .map_err(|_| {
                    anyhow::Error::msg("Could not build Azure workload identity HTTP client")
                })?;
                workload_token(&client, url, &client_id, Path::new(&token_file)).await
            }
            Self::Cli => {
                let binary = crate::acp_cli::resolve_binary_path(
                    "Azure CLI",
                    "az",
                    None,
                    std::env::var_os("PATH").as_deref(),
                    std::env::var_os("PATHEXT").as_deref(),
                )?;
                cli_token(&binary, TOKEN_TIMEOUT).await
            }
        }
    }
}

fn identity_env(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) => bail!("Azure identity environment variable {name} is empty"),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("Azure identity environment variable {name} is not valid Unicode")
        }
    }
}

fn required_identity_env(name: &str) -> Result<String> {
    identity_env(name)?
        .ok_or_else(|| anyhow::Error::msg(format!("Azure workload identity requires {name}")))
}

fn token_client() -> reqwest::ClientBuilder {
    Client::builder()
        .timeout(TOKEN_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
}

fn managed_endpoint(endpoint: &str) -> Result<Url> {
    let url = Url::parse(endpoint).map_err(|_| anyhow::Error::msg("Invalid IDENTITY_ENDPOINT"))?;
    let host = url
        .host_str()
        .context("IDENTITY_ENDPOINT must have a host")?;
    let local = host == "localhost"
        || match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_link_local(),
            Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unicast_link_local(),
            Err(_) => false,
        };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        "IDENTITY_ENDPOINT must use HTTPS or local HTTP (loopback or link-local)"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "IDENTITY_ENDPOINT must not contain credentials or a fragment"
    );
    Ok(url)
}

async fn managed_token(
    endpoint: &str,
    version: &str,
    (header, header_value): (&str, HeaderValue),
    client_id: Option<&str>,
    timeout: Duration,
) -> Result<AccessToken> {
    let endpoint = managed_endpoint(endpoint)?;
    let client = token_client()
        .no_proxy()
        .resolve_to_addrs(
            "localhost",
            &[
                (Ipv4Addr::LOCALHOST, 0).into(),
                (Ipv6Addr::LOCALHOST, 0).into(),
            ],
        )
        .build()
        .map_err(|_| anyhow::Error::msg("Could not build Azure managed identity HTTP client"))?;
    let mut request = client
        .get(endpoint)
        .query(&[("api-version", version), ("resource", RESOURCE)])
        .header(header, header_value);
    if let Some(client_id) = client_id {
        request = request.query(&[("client_id", client_id)]);
    }

    tokio::time::timeout(timeout, async {
        let mut delays = [1, 2, 4].into_iter();
        let response = loop {
            let response = request
                .try_clone()
                .context("Could not clone Azure managed identity request")?
                .send()
                .await;
            let retryable = match &response {
                Ok(response) => retryable_status(response.status().as_u16()),
                Err(error) => error.is_timeout(),
            };
            match delays.next().filter(|_| retryable) {
                Some(delay) => tokio::time::sleep(Duration::from_secs(delay)).await,
                None => break response,
            }
        };
        let token: ManagedResponse = token_response(response, "managed identity").await?;
        let expires_at = token
            .expires_on
            .parse()
            .context("Invalid Azure managed identity expiry")?;
        AccessToken::new(&token.access_token, expires_at)
    })
    .await
    .context("Azure managed identity token acquisition timed out")?
}

fn workload_url(authority: Option<&str>, tenant: &str) -> Result<Url> {
    ensure!(
        !tenant.is_empty()
            && tenant
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            && tenant != "."
            && tenant != "..",
        "Invalid AZURE_TENANT_ID"
    );
    let mut url = Url::parse(authority.unwrap_or("https://login.microsoftonline.com"))
        .map_err(|_| anyhow::Error::msg("Invalid AZURE_AUTHORITY_HOST"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "AZURE_AUTHORITY_HOST must be an HTTPS origin"
    );
    url.set_path(&format!("/{tenant}/oauth2/v2.0/token"));
    Ok(url)
}

async fn workload_token(
    client: &Client,
    url: Url,
    client_id: &str,
    file: &Path,
) -> Result<AccessToken> {
    let assertion = tokio::fs::read_to_string(file)
        .await
        .map_err(|_| anyhow::Error::msg("Could not read AZURE_FEDERATED_TOKEN_FILE"))?;
    ensure!(
        !assertion.trim().is_empty(),
        "AZURE_FEDERATED_TOKEN_FILE is empty"
    );
    let issued_at = Utc::now().timestamp();
    let response = client
        .post(url)
        .form(&[
            ("client_id", client_id),
            ("scope", SCOPE),
            ("grant_type", "client_credentials"),
            (
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
            ),
            ("client_assertion", assertion.trim()),
        ])
        .send()
        .await;
    let token: WorkloadResponse = token_response(response, "workload identity").await?;
    AccessToken::new(
        &token.access_token,
        issued_at.saturating_add(token.expires_in),
    )
}

async fn cli_token(binary: &Path, timeout: Duration) -> Result<AccessToken> {
    let mut command = tokio::process::Command::new(binary);
    let output = tokio::time::timeout(
        timeout,
        command
            .args([
                "account",
                "get-access-token",
                "--scope",
                SCOPE,
                "-o",
                "json",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Azure CLI token request timed out")?
    .context("Could not run Azure CLI (az)")?;
    ensure!(
        output.status.success(),
        "Azure CLI token request failed ({}). Sign in with az login.",
        output.status
    );
    let token: CliResponse = serde_json::from_slice(&output.stdout).map_err(|_| {
        anyhow::Error::msg(
            "Invalid Azure CLI token response. Azure CLI 2.54.0 or later is required.",
        )
    })?;
    AccessToken::new(&token.access_token, token.expires_on)
}

async fn token_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Result<Response>,
    source: &str,
) -> Result<T> {
    let response = response
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Azure {source} token request failed"))?;
    let status = response.status();
    if !status.is_success() {
        let message = format!("Azure {source} token request failed (HTTP {status})");
        return Err(match response.error_for_status_ref() {
            Err(error) => anyhow::Error::new(error.without_url()).context(message),
            Ok(_) => crate::reliable::ProviderHttpError::new(status, message).into(),
        });
    }
    let invalid = || anyhow::Error::msg(format!("Invalid Azure {source} token response"));
    let body = crate::compatible::read_body_capped(response, MAX_TOKEN_RESPONSE_BYTES)
        .await
        .map_err(|error| match error.downcast::<reqwest::Error>() {
            Ok(error) if error.is_timeout() => anyhow::Error::new(error.without_url())
                .context(format!("Azure {source} token response timed out")),
            _ => invalid(),
        })?;
    serde_json::from_slice(&body).map_err(|_| invalid())
}

#[derive(Deserialize)]
struct ManagedResponse {
    access_token: String,
    expires_on: String,
}

#[derive(Deserialize)]
struct WorkloadResponse {
    access_token: String,
    expires_in: i64,
}

#[derive(Deserialize)]
struct CliResponse {
    #[serde(rename = "accessToken")]
    access_token: String,
    expires_on: i64,
}

#[cfg(test)]
mod tests;

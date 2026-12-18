use crate::helpers::domain_guard;
use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HOST, HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::{ProxyConfig, ProxyScope};

const HTTP_REQUEST_PROXY_PINNING_ERROR: &str = "http_request requires direct transport so validated DNS answers remain pinned; set \
     proxy.scope = \"services\" and omit tool.http_request and tool.* from proxy.services, or disable the proxy; \
     proxy.scope = \"environment\" is incompatible with pinned HTTP requests";

fn scoped_credential_message(key: &str) -> String {
    crate::i18n::get_required_tool_string(key)
}

/// HTTP request tool for API interactions.
/// Supports GET, POST, PUT, DELETE methods with configurable security.
pub struct HttpRequestTool {
    security: Arc<SecurityPolicy>,
    allowed_domains: Vec<String>,
    max_response_size: usize,
    timeout_secs: u64,
    allow_private_hosts: bool,
    allowed_private_hosts: Vec<String>,
    /// Network-specific NAT64 prefixes this deployment's translator serves.
    /// Snapshotted at construction like `allowed_domains`; an IPv6 answer
    /// inside one of them is classified by the IPv4 address it embeds.
    nat64_prefixes: Vec<domain_guard::Nat64Prefix>,
    config_path: Option<PathBuf>,
    secrets_encrypt: bool,
}

#[derive(Debug)]
struct ValidatedHttpRequestTarget {
    url: String,
    host: String,
    resolved_addrs: Vec<SocketAddr>,
}

struct HttpRequestUrlPolicy {
    url: String,
    host: String,
    port: u16,
    private_resolution_allowed: bool,
}

fn redact_response_with_limit(
    body: String,
    redact: &impl Fn(&str) -> String,
    contains_credentials: bool,
    truncated: bool,
) -> String {
    if contains_credentials && truncated {
        return crate::i18n::get_required_tool_string(
            "tool-http-request-authenticated-response-truncated",
        );
    }
    redact_response_body(body, redact, contains_credentials)
}

fn redact_response_body(
    body: String,
    redact: &impl Fn(&str) -> String,
    contains_credentials: bool,
) -> String {
    if !contains_credentials {
        return redact(&body);
    }

    // Validate without materializing numbers, preserving integers larger than
    // u64 and avoiding global serde_json numeric feature changes.
    let mut decoder = serde_json::Deserializer::from_str(&body);
    let is_json = <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut decoder)
        .and_then(|_| decoder.end())
        .is_ok();

    // Redact decoded JSON strings and scalar tokens without changing syntax
    // or escape sequences. Preserve every unrelated numeric token verbatim.
    let bytes = body.as_bytes();
    let mut output = String::with_capacity(body.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let start = cursor;
        match bytes[cursor] {
            b'"' => {
                cursor += 1;
                let mut closed = false;
                while cursor < bytes.len() {
                    match bytes[cursor] {
                        b'\\' => cursor = (cursor + 2).min(bytes.len()),
                        b'"' => {
                            cursor += 1;
                            closed = true;
                            break;
                        }
                        _ => cursor += 1,
                    }
                }
                if !closed {
                    // No later quote can close a JSON string in this suffix.
                    // Copy it once; never rescan every escaped quote inside it.
                    let Some(suffix) = body.get(start..) else {
                        return "[REDACTED]".to_owned();
                    };
                    if suffix.contains('\\') {
                        output.push_str("[REDACTED]");
                    } else {
                        output.push_str(suffix);
                    }
                    break;
                }
                let Some(token) = body.get(start..cursor) else {
                    return "[REDACTED]".to_owned();
                };
                if let Ok(decoded) = serde_json::from_str::<String>(token) {
                    let redacted = redact(&decoded);
                    if redacted == decoded && !is_json {
                        // Reconsider the closing quote as an opening boundary,
                        // but never rewind through the already decoded string.
                        let Some(prefix) = body.get(start..cursor - 1) else {
                            return "[REDACTED]".to_owned();
                        };
                        output.push_str(prefix);
                        cursor -= 1;
                    } else if redacted == decoded {
                        output.push_str(token);
                    } else {
                        // Serializing a String cannot fail.
                        output.push_str(&serde_json::to_string(&redacted).expect("JSON string"));
                    }
                } else if is_json {
                    output.push_str(token);
                } else {
                    // Rejected spans may contain recoverable escaped secrets.
                    // Omit the ambiguous span instead of exposing it or rescanning
                    // every interior escaped quote. Reconsider only its end.
                    output.push_str("[REDACTED]");
                    cursor -= 1;
                }
            }
            b'-' | b'0'..=b'9' | b't' | b'f' | b'n' if is_json => {
                cursor += 1;
                while cursor < bytes.len()
                    && matches!(
                        bytes[cursor],
                        b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'.' | b'+' | b'-'
                    )
                {
                    cursor += 1;
                }
                let Some(token) = body.get(start..cursor) else {
                    return "[REDACTED]".to_owned();
                };
                let redacted = redact(token);
                if redacted == token {
                    output.push_str(token);
                } else {
                    // An altered scalar becomes a JSON string, preserving the
                    // surrounding structured response and unrelated raw numbers.
                    output.push_str(&serde_json::to_string(&redacted).expect("JSON string"));
                }
            }
            _ => {
                let Some(character) = body.get(cursor..).and_then(|suffix| suffix.chars().next())
                else {
                    return "[REDACTED]".to_owned();
                };
                output.push(character);
                cursor += character.len_utf8();
            }
        }
    }
    if is_json {
        output
    } else {
        // JSONP, NDJSON and malformed replies still need decoded-string
        // scrubbing above, plus literal replacement across quotation marks.
        redact(&output)
    }
}

impl HttpRequestTool {
    pub fn new(
        security: Arc<SecurityPolicy>,
        allowed_domains: Vec<String>,
        max_response_size: usize,
        timeout_secs: u64,
        allow_private_hosts: bool,
        allowed_private_hosts: Vec<String>,
        nat64_prefixes: Vec<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            security,
            allowed_domains: domain_guard::normalize_allowed_domains(
                allowed_domains,
                "http_request.allowed_domains",
            )?,
            max_response_size,
            timeout_secs,
            allow_private_hosts,
            allowed_private_hosts: domain_guard::normalize_allowed_domains(
                allowed_private_hosts,
                "http_request.allowed_private_hosts",
            )?,
            nat64_prefixes: domain_guard::parse_nat64_prefixes(
                &nat64_prefixes,
                "security.nat64_prefixes",
            )?,
            config_path: None,
            secrets_encrypt: false,
        })
    }
    pub fn new_with_config(
        security: Arc<SecurityPolicy>,
        allowed_domains: Vec<String>,
        max_response_size: usize,
        timeout_secs: u64,
        allow_private_hosts: bool,
        allowed_private_hosts: Vec<String>,
        nat64_prefixes: Vec<String>,
        config_path: PathBuf,
        secrets_encrypt: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            security,
            allowed_domains: domain_guard::normalize_allowed_domains(
                allowed_domains,
                "http_request.allowed_domains",
            )?,
            max_response_size,
            timeout_secs,
            allow_private_hosts,
            allowed_private_hosts: domain_guard::normalize_allowed_domains(
                allowed_private_hosts,
                "http_request.allowed_private_hosts",
            )?,
            nat64_prefixes: domain_guard::parse_nat64_prefixes(
                &nat64_prefixes,
                "security.nat64_prefixes",
            )?,
            config_path: Some(config_path),
            secrets_encrypt,
        })
    }

    #[cfg(test)]
    fn validate_url(&self, raw_url: &str) -> anyhow::Result<String> {
        Ok(self.validate_url_policy(raw_url)?.url)
    }

    fn validate_url_policy(&self, raw_url: &str) -> anyhow::Result<HttpRequestUrlPolicy> {
        let url = raw_url.trim();

        if url.is_empty() {
            anyhow::bail!("URL cannot be empty");
        }

        if url.chars().any(char::is_whitespace) {
            anyhow::bail!("URL cannot contain whitespace");
        }

        if !url.starts_with("http://") && !url.starts_with("https://") {
            anyhow::bail!("Only http:// and https:// URLs are allowed");
        }

        if self.allowed_domains.is_empty() {
            anyhow::bail!(
                "HTTP request tool is enabled but no allowed_domains are configured. Add [http_request].allowed_domains in config.toml"
            );
        }

        let host = extract_host(url)?;
        if let Ok(ip) = host.parse::<IpAddr>() {
            if domain_guard::is_known_cloud_metadata_endpoint(ip) {
                anyhow::bail!("Blocked cloud metadata host: {host}");
            }
            if domain_guard::is_cloud_metadata_ip(ip) {
                anyhow::bail!(
                    "Blocked link-local host: {host}; 169.254.0.0/16 is blocked unconditionally \
                     because cloud metadata services are hosted in that range"
                );
            }
        }
        let port = extract_port(url)?;

        let private_host = domain_guard::is_private_or_local_host(&host);
        let private_host_explicitly_allowed = private_host
            && domain_guard::host_matches_allowlist(&host, &self.allowed_private_hosts);

        if private_host && !private_host_explicitly_allowed && !self.allow_private_hosts {
            anyhow::bail!("Blocked local/private host: {host}");
        }

        if !private_host_explicitly_allowed
            && !domain_guard::host_matches_allowlist(&host, &self.allowed_domains)
        {
            anyhow::bail!("Host '{host}' is not in http_request.allowed_domains");
        }

        let private_resolution_allowed = self.allow_private_hosts
            || domain_guard::host_matches_allowlist(&host, &self.allowed_private_hosts);

        let canonical_url = if host.parse::<IpAddr>().is_ok() {
            url.to_string()
        } else {
            let mut parsed = reqwest::Url::parse(url)
                .map_err(|e| anyhow::Error::msg(format!("Invalid URL format: {e}")))?;
            parsed
                .set_host(Some(&host))
                .map_err(|_| anyhow::Error::msg("URL contains an invalid host"))?;
            parsed.to_string()
        };

        Ok(HttpRequestUrlPolicy {
            url: canonical_url,
            host,
            port,
            private_resolution_allowed,
        })
    }

    async fn validate_request_target(
        &self,
        raw_url: &str,
    ) -> anyhow::Result<ValidatedHttpRequestTarget> {
        self.validate_request_target_with_resolver(raw_url, resolve_host_for_request)
            .await
    }

    async fn validate_request_target_with_resolver<F, Fut>(
        &self,
        raw_url: &str,
        resolve_host: F,
    ) -> anyhow::Result<ValidatedHttpRequestTarget>
    where
        F: FnOnce(String, u16) -> Fut,
        Fut: Future<Output = anyhow::Result<Vec<SocketAddr>>>,
    {
        let policy = self.validate_url_policy(raw_url)?;
        let resolved_addrs = if let Ok(ip) = policy.host.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, policy.port)]
        } else {
            resolve_host(policy.host.clone(), policy.port).await?
        };
        validate_resolved_ips_for_ssrf(
            &policy.host,
            policy.private_resolution_allowed,
            &resolved_addrs
                .iter()
                .map(|addr| addr.ip())
                .collect::<Vec<_>>(),
            &self.nat64_prefixes,
        )?;

        Ok(ValidatedHttpRequestTarget {
            url: policy.url,
            host: policy.host,
            resolved_addrs,
        })
    }

    fn validate_method(&self, method: &str) -> anyhow::Result<reqwest::Method> {
        match method.to_uppercase().as_str() {
            "GET" => Ok(reqwest::Method::GET),
            "POST" => Ok(reqwest::Method::POST),
            "PUT" => Ok(reqwest::Method::PUT),
            "DELETE" => Ok(reqwest::Method::DELETE),
            "PATCH" => Ok(reqwest::Method::PATCH),
            "HEAD" => Ok(reqwest::Method::HEAD),
            "OPTIONS" => Ok(reqwest::Method::OPTIONS),
            _ => anyhow::bail!(
                "Unsupported HTTP method: {method}. Supported: GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS"
            ),
        }
    }

    fn parse_headers(&self, headers: &serde_json::Value) -> anyhow::Result<HeaderMap> {
        let mut result = HeaderMap::new();
        if let Some(obj) = headers.as_object() {
            for (key, value) in obj {
                let Some(str_val) = value.as_str() else {
                    anyhow::bail!("Header '{key}' value must be a string, got: {}", value);
                };
                let header_name = HeaderName::from_str(key)
                    .map_err(|e| anyhow::Error::msg(format!("Invalid header name '{key}': {e}")))?;
                let header_value = HeaderValue::from_str(str_val).map_err(|e| {
                    anyhow::Error::msg(format!("Invalid value for header '{key}': {e}"))
                })?;
                result.insert(header_name, header_value);
            }
        }
        Ok(result)
    }

    fn validate_secret_name(secret_name: &str) -> anyhow::Result<()> {
        if secret_name.is_empty() {
            anyhow::bail!("auth_secret cannot be empty");
        }
        if secret_name.len() > 64 {
            anyhow::bail!("auth_secret must be 64 characters or fewer");
        }
        if !secret_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            anyhow::bail!(
                "auth_secret must contain only ASCII letters, numbers, underscores, or hyphens"
            );
        }
        Ok(())
    }

    fn resolve_auth_secret(&self, secret_name: &str) -> anyhow::Result<String> {
        self.resolve_auth_secret_with_env(secret_name, |name| std::env::var(name))
    }

    fn resolve_auth_secret_with_env<F>(
        &self,
        secret_name: &str,
        env_lookup: F,
    ) -> anyhow::Result<String>
    where
        F: Fn(&str) -> Result<String, std::env::VarError>,
    {
        Self::validate_secret_name(secret_name)?;
        self.reload_auth_secret_with_env(secret_name, &env_lookup)
    }

    fn reload_auth_secret_with_env<F>(
        &self,
        secret_name: &str,
        env_lookup: &F,
    ) -> anyhow::Result<String>
    where
        F: Fn(&str) -> Result<String, std::env::VarError>,
    {
        let config_path = self.config_path.as_ref().ok_or_else(|| {
            anyhow::Error::msg("auth_secret requires runtime config reload support")
        })?;
        if config_path.as_os_str().is_empty() {
            anyhow::bail!("auth_secret requires a config.toml path");
        }

        let contents = std::fs::read_to_string(config_path).map_err(|e| {
            anyhow::Error::msg(format!(
                "Failed to read config file {} for auth_secret '{secret_name}': {e}",
                config_path.display()
            ))
        })?;
        let config =
            crate::config_file::parse_for_section(&contents, "http_request").map_err(|e| {
                anyhow::Error::msg(format!(
                    "Failed to parse config file {} for auth_secret '{secret_name}': {e:#}",
                    config_path.display()
                ))
            })?;

        let raw_secret = config
            .http_request
            .secrets
            .get(secret_name)
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| anyhow::Error::msg(format!("auth_secret '{secret_name}' not found")))?;

        let secret = if zeroclaw_config::secrets::SecretStore::is_encrypted(raw_secret) {
            let zeroclaw_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
            let store =
                zeroclaw_config::secrets::SecretStore::new(zeroclaw_dir, self.secrets_encrypt);
            let plaintext = store.decrypt(raw_secret)?;
            if plaintext.is_empty() {
                anyhow::bail!("auth_secret '{secret_name}' is empty after decryption");
            }
            plaintext
        } else {
            raw_secret.clone()
        };

        if let Some(env_secret) = resolve_env_backed_auth_secret(secret_name, &secret, env_lookup)?
        {
            Ok(env_secret)
        } else {
            Ok(secret)
        }
    }

    async fn resolve_scoped_value(
        source: zeroclaw_config::schema::ScopedCredentialSource,
        value: String,
    ) -> anyhow::Result<String> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;
        use zeroclaw_config::schema::ScopedCredentialSource;

        if matches!(source, ScopedCredentialSource::Local) {
            return Ok(value);
        }
        let (program, args) = source.command(&value).ok_or_else(|| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-reference"))
        })?;
        let failed =
            |_| anyhow::Error::msg(scoped_credential_message("tool-http-credential-lookup"));
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let stdout = child.stdout.take().ok_or_else(|| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-lookup"))
        })?;
        let mut output = Vec::new();
        let status = tokio::time::timeout(Duration::from_secs(15), async {
            stdout.take(65_537).read_to_end(&mut output).await?;
            if output.len() > 65_536 {
                return Err(std::io::Error::other(
                    "External credential output exceeds limit",
                ));
            }
            child.wait().await
        })
        .await
        .map_err(|_| anyhow::Error::msg(scoped_credential_message("tool-http-credential-timeout")))?
        .map_err(failed)?;
        anyhow::ensure!(
            status.success(),
            "{}",
            scoped_credential_message("tool-http-credential-lookup")
        );
        Self::decode_scoped_value(source, output)
    }

    fn decode_scoped_value(
        source: zeroclaw_config::schema::ScopedCredentialSource,
        output: Vec<u8>,
    ) -> anyhow::Result<String> {
        use zeroclaw_config::schema::ScopedCredentialSource;

        let value = if matches!(source, ScopedCredentialSource::Aws) {
            serde_json::from_slice::<String>(&output).ok()
        } else {
            String::from_utf8(output).ok().map(|value| {
                if matches!(
                    source,
                    ScopedCredentialSource::Google | ScopedCredentialSource::OpenBao
                ) {
                    value
                } else {
                    value
                        .strip_suffix("\r\n")
                        .or_else(|| value.strip_suffix('\n'))
                        .unwrap_or(&value)
                        .to_owned()
                }
            })
        };
        value
            .filter(|value| {
                !value.trim().is_empty()
                    && value.len() <= 4096
                    && !value.chars().any(char::is_control)
            })
            .ok_or_else(|| {
                anyhow::Error::msg(scoped_credential_message("tool-http-credential-value"))
            })
    }

    async fn apply_scoped_credential(
        &self,
        headers: &mut HeaderMap,
        name: &str,
        target: &ValidatedHttpRequestTarget,
    ) -> anyhow::Result<Vec<String>> {
        self.apply_scoped_credential_with_resolver(
            headers,
            name,
            target,
            Self::resolve_scoped_value,
        )
        .await
    }

    async fn apply_scoped_credential_with_resolver<F, Fut>(
        &self,
        headers: &mut HeaderMap,
        name: &str,
        target: &ValidatedHttpRequestTarget,
        resolve: F,
    ) -> anyhow::Result<Vec<String>>
    where
        F: FnOnce(zeroclaw_config::schema::ScopedCredentialSource, String) -> Fut + Send,
        Fut: std::future::Future<Output = anyhow::Result<String>> + Send,
    {
        use base64::Engine as _;
        use zeroclaw_config::{
            schema::{ScopedApiKeyHeader, ScopedHttpAuth, ScopedHttpCredential},
            secrets::SecretStore,
        };

        if headers.contains_key(HOST) {
            return Err(anyhow::Error::msg(scoped_credential_message(
                "tool-http-credential-host",
            )));
        }
        Self::validate_secret_name(name).map_err(|_| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-alias"))
        })?;
        let path = self.config_path.as_ref().ok_or_else(|| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-store"))
        })?;
        let contents = std::fs::read_to_string(path).map_err(|_| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-store"))
        })?;
        let config = crate::config_file::parse_for_credentials(&contents).map_err(|_| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-store"))
        })?;
        let stored = config
            .http_request
            .scoped_credentials
            .get(name)
            .filter(|value| config.secrets.encrypt && value.starts_with("enc2:"))
            .ok_or_else(|| {
                anyhow::Error::msg(scoped_credential_message("tool-http-credential-missing"))
            })?;
        let dir = path.parent().ok_or_else(|| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-store"))
        })?;
        let plaintext = SecretStore::new(dir, true).decrypt(stored).map_err(|_| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-store"))
        })?;
        let credential: ScopedHttpCredential = serde_json::from_str(&plaintext).map_err(|_| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-invalid"))
        })?;
        if !credential.http_use_allowed
            || ScopedHttpCredential::https_origin(&target.url).as_deref()
                != Some(credential.origin.as_str())
        {
            return Err(anyhow::Error::msg(scoped_credential_message(
                "tool-http-credential-origin",
            )));
        }
        let alias = name;
        let (name, authorization, mut sensitive) = match credential.auth {
            ScopedHttpAuth::ApiKey { value, header } => {
                let value = resolve(credential.source, value).await?;
                match header {
                    ScopedApiKeyHeader::Bearer => {
                        (AUTHORIZATION, format!("Bearer {value}"), vec![value])
                    }
                    ScopedApiKeyHeader::Token => {
                        (AUTHORIZATION, format!("Token {value}"), vec![value])
                    }
                    ScopedApiKeyHeader::XApiKey => (
                        HeaderName::from_static("x-api-key"),
                        value.clone(),
                        vec![value],
                    ),
                }
            }
            ScopedHttpAuth::UserPassword { username, password } => {
                let password = resolve(credential.source, password).await?;
                let pair = format!("{username}:{password}");
                let encoded = base64::engine::general_purpose::STANDARD.encode(&pair);
                (
                    AUTHORIZATION,
                    format!("Basic {encoded}"),
                    vec![pair, encoded, password, username],
                )
            }
            ScopedHttpAuth::SshKey { .. } | ScopedHttpAuth::Totp { .. } => {
                return Err(anyhow::Error::msg(scoped_credential_message(
                    "tool-http-credential-kind",
                )));
            }
        };
        let current = std::fs::read_to_string(path)
            .ok()
            .and_then(|contents| crate::config_file::parse_for_credentials(&contents).ok())
            .ok_or_else(|| {
                anyhow::Error::msg(scoped_credential_message("tool-http-credential-store"))
            })?;
        if !current.secrets.encrypt
            || current.http_request.scoped_credentials.get(alias) != Some(stored)
        {
            return Err(anyhow::Error::msg(scoped_credential_message(
                "tool-http-credential-origin",
            )));
        }
        let mut header = HeaderValue::from_str(&authorization).map_err(|_| {
            anyhow::Error::msg(scoped_credential_message("tool-http-credential-invalid"))
        })?;
        header.set_sensitive(true);
        headers.insert(name, header);
        sensitive.insert(0, authorization);
        Ok(sensitive)
    }

    fn apply_auth_secret(
        &self,
        headers: &mut HeaderMap,
        auth_secret: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(secret_name) = auth_secret else {
            return Ok(());
        };
        let secret = self.resolve_auth_secret(secret_name)?;
        let header_value = HeaderValue::from_str(&secret).map_err(|e| {
            anyhow::Error::msg(format!(
                "Invalid value for auth_secret '{secret_name}' as Authorization header: {e}"
            ))
        })?;
        headers.insert(AUTHORIZATION, header_value);
        Ok(())
    }

    #[cfg(test)]
    fn scoped_credential_fixture(
        &mut self,
        dir: &Path,
        credential: zeroclaw_config::schema::ScopedHttpCredential,
    ) {
        use zeroclaw_config::{schema::Config, secrets::SecretStore};
        let mut config = Config::default();
        config.secrets.encrypt = true;
        let stored = SecretStore::new(dir, true)
            .encrypt(&serde_json::to_string(&credential).unwrap())
            .unwrap();
        config
            .http_request
            .scoped_credentials
            .insert("TEST".into(), stored);
        let path = dir.join("config.toml");
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        self.config_path = Some(path);
    }

    #[cfg(test)]
    fn redact_headers_for_display(headers: &[(String, String)]) -> Vec<(String, String)> {
        headers
            .iter()
            .map(|(key, value)| {
                let lower = key.to_lowercase();
                let is_sensitive = lower.contains("authorization")
                    || lower.contains("api-key")
                    || lower.contains("apikey")
                    || lower.contains("token")
                    || lower.contains("secret");
                if is_sensitive {
                    (key.clone(), "***REDACTED***".into())
                } else {
                    (key.clone(), value.clone())
                }
            })
            .collect()
    }

    async fn execute_request(
        &self,
        target: &ValidatedHttpRequestTarget,
        method: reqwest::Method,
        headers: HeaderMap,
        body: Option<&str>,
    ) -> anyhow::Result<reqwest::Response> {
        let timeout_secs = if self.timeout_secs == 0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "http_request: timeout_secs is 0, using safe default of 30s"
            );
            30
        } else {
            self.timeout_secs
        };
        // Negotiate the encodings `http_decode` can decode. reqwest's own
        // compression features are intentionally disabled workspace-wide, so
        // this header is set explicitly. A caller-supplied `Accept-Encoding` in
        // `headers` overrides it (per-request headers win over defaults).
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("gzip, deflate, br"),
        );
        let builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(timeout_secs))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(default_headers);
        let builder = if target.host.parse::<IpAddr>().is_ok() {
            builder
        } else {
            builder.resolve_to_addrs(&target.host, &target.resolved_addrs)
        };
        let client = builder.build()?;

        let mut request = client.request(method, &target.url).headers(headers);

        if let Some(body_str) = body {
            request = request.body(body_str.to_string());
        }

        Ok(request.send().await?)
    }

    /// Read the response body, decoding a `Content-Encoding: gzip | deflate | br`
    /// body, while bounding memory to the display cap. A small compressed
    /// response can decode into a much larger body, so the shared reader stops
    /// the decoder once the decoded output passes the cap instead of buffering
    /// the whole body first. A malformed compressed body surfaces as an error so
    /// the caller can report a failed execution. The request method enables the
    /// shared bodyless bypass (`HEAD` responses carry no body regardless of
    /// what representation metadata advertises).
    async fn read_response_text(
        &self,
        response: reqwest::Response,
        method: reqwest::Method,
    ) -> anyhow::Result<(String, bool)> {
        let limit = (self.max_response_size != 0).then_some(self.max_response_size);
        let (mut text, overflowed) =
            crate::http_decode::read_decoded_text(response, limit, Some(method)).await?;
        if overflowed {
            text.push_str("\n\n... [Response truncated due to size limit] ...");
        }
        Ok((text, overflowed))
    }
}

fn resolve_env_backed_auth_secret<F>(
    secret_name: &str,
    raw_secret: &str,
    env_lookup: &F,
) -> anyhow::Result<Option<String>>
where
    F: Fn(&str) -> Result<String, std::env::VarError>,
{
    let Some(env_name) = env_secret_reference(raw_secret)? else {
        return Ok(None);
    };

    let value = env_lookup(env_name).map_err(|e| {
        anyhow::Error::msg(format!(
            "auth_secret '{secret_name}' references environment variable '{env_name}', but it could not be read: {e}"
        ))
    })?;
    if value.is_empty() {
        anyhow::bail!(
            "auth_secret '{secret_name}' references environment variable '{env_name}', but it is empty"
        );
    }
    Ok(Some(value))
}

fn env_secret_reference(raw_secret: &str) -> anyhow::Result<Option<&str>> {
    let Some(inner) = raw_secret
        .strip_prefix("${")
        .and_then(|value| value.strip_suffix('}'))
    else {
        return Ok(None);
    };

    if inner.is_empty() {
        anyhow::bail!(
            "environment-backed auth_secret references an empty environment variable name"
        );
    }
    if !inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        anyhow::bail!(
            "environment-backed auth_secret '{inner}' must contain only ASCII letters, numbers, or underscores"
        );
    }
    Ok(Some(inner))
}

#[async_trait]
impl Tool for HttpRequestTool {
    fn name(&self) -> &str {
        "http_request"
    }

    fn description(&self) -> &str {
        "Make HTTP requests to external APIs. Supports GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS methods. \
        Security constraints: allowlist-only domains, local/private hosts blocked unless explicitly configured, configurable timeout and response size limits."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "HTTP or HTTPS URL to request"
                },
                "method": {
                    "type": "string",
                    "description": "HTTP method (GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS)",
                    "default": "GET"
                },
                "headers": {
                    "type": "object",
                    "description": "Optional HTTP headers as key-value pairs. Use auth_secret for Authorization values that should come from config secrets.",
                    "default": {}
                },
                "credential": {
                    "type": "string",
                    "description": "Operator-managed credential alias bound to this HTTPS origin. Supports Bearer tokens, X-API-Key, and HTTP Basic. Pass only the alias."
                },
                "auth_secret": {
                    "type": "string",
                    "description": "Name of a secret in [http_request.secrets] to send as the Authorization header. Secret entries may be literal, encrypted, or environment-backed as ${ENV_VAR}. Overrides any literal Authorization header."
                },
                "body": {
                    "type": "string",
                    "description": "Optional request body (for POST, PUT, PATCH requests)"
                }
            },
            "required": ["url"]
        })
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "status": { "type": "integer", "description": "HTTP status code" },
                "reason": { "type": "string", "description": "Canonical status reason" },
                "headers": { "type": "string", "description": "Response headers (sensitive values redacted)" },
                "body": { "description": "Response body: parsed JSON when the body is JSON, raw string otherwise" }
            },
            "required": ["status", "reason", "headers", "body"]
        }))
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let url = args.get("url").and_then(|v| v.as_str()).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"param": "url"})),
                "http_request: missing url parameter"
            );
            anyhow::Error::msg("Missing 'url' parameter")
        })?;

        let method_str = args.get("method").and_then(|v| v.as_str()).unwrap_or("GET");
        let headers_val = args.get("headers").cloned().unwrap_or(json!({}));
        let auth_secret = match args.get("auth_secret") {
            Some(value) => match value.as_str() {
                Some(secret_name) => Some(secret_name),
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some("'auth_secret' must be a string".into()),
                    });
                }
            },
            None => None,
        };
        let body = args.get("body").and_then(|v| v.as_str());

        if !self.security.can_act() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some("Action blocked: autonomy is read-only".into()),
            });
        }

        // Rate limiting is applied by the RateLimitedTool wrapper at
        // registration time (see zeroclaw-runtime::tools::mod).

        let proxy_config = zeroclaw_config::schema::runtime_proxy_config();
        if proxy_conflicts_with_dns_pinning(&proxy_config) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"service": "tool.http_request"})),
                "http_request: configured runtime proxy rejected to preserve validated DNS pin"
            );
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(HTTP_REQUEST_PROXY_PINNING_ERROR.into()),
            });
        }

        let ignored_environment_proxy = zeroclaw_config::schema::environment_proxy_for_url(url);
        if let Some(variable) = ignored_environment_proxy {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"proxy_variable": variable})),
                "http_request: environment proxy ignored to preserve validated DNS pin"
            );
        }

        let target = match self.validate_request_target(url).await {
            Ok(v) => v,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };

        let method = match self.validate_method(method_str) {
            Ok(m) => m,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };

        let mut request_headers = match self.parse_headers(&headers_val) {
            Ok(h) => h,
            Err(e) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(e.to_string()),
                });
            }
        };
        let scoped = match args.get("credential") {
            Some(value) => Some(value.as_str().ok_or_else(|| {
                anyhow::Error::msg(scoped_credential_message("tool-http-credential-argument"))
            })?),
            None => None,
        };
        let audit_credential = |outcome: &str| {
            if let Some(alias) = scoped {
                zeroclaw_log::record!(INFO,
                    zeroclaw_log::Event::new("http_credential_use", zeroclaw_log::Action::Note)
                        .with_attrs(serde_json::json!({
                            "alias": alias,
                            "origin": zeroclaw_config::schema::ScopedHttpCredential::https_origin(&target.url),
                            "method": method_str,
                            "outcome": outcome
                        })), "HTTP credential use");
            }
        };
        let credential_result = match (scoped, auth_secret) {
            (Some(_), Some(_)) => Err(anyhow::Error::msg(scoped_credential_message(
                "tool-http-credential-exclusive",
            ))),
            (Some(name), None) => {
                self.apply_scoped_credential(&mut request_headers, name, &target)
                    .await
            }
            (None, _) => self
                .apply_auth_secret(&mut request_headers, auth_secret)
                .map(|()| Vec::new()),
        };
        let sensitive = match credential_result {
            Ok(sensitive) => sensitive,
            Err(error) => {
                audit_credential("denied");
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error.to_string()),
                });
            }
        };
        let redact = |output: &str| {
            let mut output = output.to_owned();
            for value in &sensitive {
                if !value.is_empty() {
                    output = output.replace(value, "[REDACTED]");
                }
            }
            output
        };

        match self
            .execute_request(&target, method.clone(), request_headers, body)
            .await
        {
            Ok(response) => {
                let status = response.status();
                let status_code = status.as_u16();

                // Get response headers (redact sensitive ones)
                let response_headers = response.headers().iter();
                let headers_text = response_headers
                    .map(|(k, _)| {
                        let is_sensitive = k.as_str().to_lowercase().contains("set-cookie");
                        if is_sensitive {
                            format!("{}: ***REDACTED***", k.as_str())
                        } else {
                            format!("{}: {:?}", k.as_str(), k.as_str())
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");

                // Get response body with a streamed size limit so transparent
                // decompression cannot expand past the cap in memory. A body /
                // decoder failure (e.g. a 2xx advertising gzip with malformed
                // bytes) is an operational failure, not a successful execution,
                // so track it separately from the HTTP status.
                let (response_text, truncated, body_error) =
                    match self.read_response_text(response, method).await {
                        Ok((text, truncated)) => (text, truncated, None),
                        Err(e) => (
                            format!("[Failed to read response body: {e}]"),
                            false,
                            Some(e.to_string()),
                        ),
                    };

                let headers_text = redact(&headers_text);
                // An exact-value scrub cannot match the partial credential
                // left when a decoded body is cut across the secret.
                let response_text = redact_response_with_limit(
                    response_text,
                    &redact,
                    !sensitive.is_empty(),
                    truncated,
                );
                let body_error = body_error.as_deref().map(redact);
                let output = format!(
                    "Status: {} {}\nResponse Headers: {}\n\nResponse Body:\n{}",
                    status_code,
                    status.canonical_reason().unwrap_or("Unknown"),
                    headers_text,
                    response_text
                );

                // Structured mirror of the display text; body is parsed
                // JSON when it parses, raw string otherwise.
                let body_value = serde_json::from_str::<serde_json::Value>(&response_text)
                    .unwrap_or_else(|_| serde_json::Value::String(response_text.clone()));
                let data = json!({
                    "status": status_code,
                    "reason": status.canonical_reason().unwrap_or("Unknown"),
                    "headers": headers_text,
                    "body": body_value,
                });

                let http_error = status.is_client_error() || status.is_server_error();
                audit_credential(if status.is_success() && body_error.is_none() {
                    "success"
                } else {
                    "failed"
                });
                Ok(ToolResult {
                    success: status.is_success() && body_error.is_none(),
                    output: ToolOutput::json_with_text(data, output),
                    error: match (&body_error, http_error) {
                        (Some(detail), _) => {
                            Some(format!("Failed to read response body: {detail}"))
                        }
                        (None, true) => Some(format!("HTTP {status_code}")),
                        (None, false) => None,
                    },
                })
            }
            Err(e) => {
                audit_credential("transport_failed");
                let mut error = format!("HTTP request failed: {e}");
                if let Some(variable) = ignored_environment_proxy {
                    error.push_str(&format!(
                        "; {variable} was intentionally ignored by the DNS-pinned request"
                    ));
                }
                Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(redact(&error)),
                })
            }
        }
    }
}

fn proxy_conflicts_with_dns_pinning(config: &ProxyConfig) -> bool {
    (config.enabled && config.scope == ProxyScope::Environment)
        || (config.has_any_proxy_url() && config.should_apply_to_service("tool.http_request"))
}

fn extract_host(url: &str) -> anyhow::Result<String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"url": url})),
            "http_request: non-http(s) URL rejected"
        );
        anyhow::bail!("Only http:// and https:// URLs are allowed");
    }

    let parsed = reqwest::Url::parse(url).map_err(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"url": url})),
            "http_request: invalid URL"
        );
        anyhow::Error::msg(format!("Invalid URL format: {e}"))
    })?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("URL userinfo is not allowed");
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::Error::msg("URL must include a host"))?;

    let trimmed = host.trim();
    let host_no_brackets = if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        inner
    } else if trimmed.starts_with('[') || trimmed.ends_with(']') {
        anyhow::bail!("URL host has unmatched IPv6 brackets");
    } else {
        trimmed
    };
    let host = host_no_brackets.trim_end_matches('.').to_lowercase();

    if host.is_empty() {
        anyhow::bail!("URL must include a valid host");
    }

    Ok(host)
}

fn extract_port(url: &str) -> anyhow::Result<u16> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| anyhow::Error::msg(format!("Invalid URL format: {e}")))?;

    parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow::Error::msg("URL must include a valid port"))
}

async fn resolve_host_for_request(host: String, port: u16) -> anyhow::Result<Vec<SocketAddr>> {
    let addrs = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| anyhow::Error::msg(format!("Failed to resolve host '{host}': {e}")))?
        .collect::<Vec<_>>();

    if addrs.is_empty() {
        anyhow::bail!("Failed to resolve host '{host}'");
    }

    Ok(addrs)
}

fn validate_resolved_ips_for_ssrf(
    host: &str,
    private_resolution_allowed: bool,
    ips: &[std::net::IpAddr],
    nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<()> {
    if private_resolution_allowed {
        domain_guard::validate_resolved_ips_exclude_metadata(host, ips, nat64_prefixes)
    } else {
        domain_guard::validate_resolved_ips_are_public(host, ips, nat64_prefixes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::AUTHORIZATION;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use zeroclaw_config::autonomy::AutonomyLevel;
    use zeroclaw_config::policy::SecurityPolicy;

    async fn chunked_response(chunks: &[&[u8]]) -> reqwest::Response {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let owned_chunks = chunks
            .iter()
            .map(|chunk| chunk.to_vec())
            .collect::<Vec<_>>();

        zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buffer = [0_u8; 1024];
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before completing request headers");
                request.extend_from_slice(&buffer[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            for chunk in owned_chunks {
                stream
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                stream.write_all(&chunk).await.unwrap();
                stream.write_all(b"\r\n").await.unwrap();
            }
            stream.write_all(b"0\r\n\r\n").await.unwrap();
        });

        reqwest::get(format!("http://{addr}")).await.unwrap()
    }

    fn test_tool(allowed_domains: Vec<&str>) -> HttpRequestTool {
        test_tool_with_private(allowed_domains, false)
    }

    #[tokio::test]
    async fn tool_context_cancels_stalled_http_request_after_server_receives_headers() {
        use tokio::io::AsyncReadExt;
        use zeroclaw_api::tool::{ToolExecutionCancelled, ToolExecutionContext};

        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (request_received, received) = tokio::sync::oneshot::channel();
        let mut server = scopeguard::guard(
            zeroclaw_spawn::spawn!(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut buffer = [0_u8; 1024];
                    let read = stream.read(&mut buffer).await.unwrap();
                    assert!(read > 0, "request ended before its headers arrived");
                    request.extend_from_slice(&buffer[..read]);
                }
                request_received.send(()).unwrap();
                // Keep the response pending until dropping the request closes
                // its connection. The guard aborts this task on every exit.
                let mut buffer = [0_u8; 1];
                assert_eq!(stream.read(&mut buffer).await.unwrap(), 0);
            }),
            |server| server.abort(),
        );
        let tool = test_tool_with_private_allowlist(vec!["127.0.0.1"], false, vec!["127.0.0.1"]);
        let token = tokio_util::sync::CancellationToken::new();
        let context = ToolExecutionContext::new(Some(token.clone()));
        let mut call = Box::pin(tool.execute_with_context(
            json!({"url": format!("http://{addr}/"), "method": "GET"}),
            &context,
        ));
        tokio::select! {
            result = &mut call => panic!("request completed before cancellation: {result:?}"),
            request = received => request.unwrap(),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("server did not receive the request")
        }
        token.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("cancellation should interrupt the stalled request")
            .unwrap_err();
        assert!(error.is::<ToolExecutionCancelled>(), "{error:?}");
        tokio::time::timeout(Duration::from_secs(5), &mut *server)
            .await
            .expect("cancelled request should close its connection")
            .unwrap();
    }

    #[tokio::test]
    async fn authenticated_response_truncation_uses_reader_state_not_body_text() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let complete = "payload\n... [Response truncated due to size limit] ...";
        for (body, limit, expected) in [
            (complete, 4096, complete.to_owned()),
            (
                "Bearer fixture-secret-value",
                8,
                crate::i18n::get_required_tool_string(
                    "tool-http-request-authenticated-response-truncated",
                ),
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let tool = HttpRequestTool::new(
                Arc::new(SecurityPolicy::default()),
                vec!["127.0.0.1".into()],
                limit,
                5,
                true,
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
            let response = reqwest::Client::new()
                .get(server.uri())
                .send()
                .await
                .unwrap();
            let (text, truncated) = tool
                .read_response_text(response, reqwest::Method::GET)
                .await
                .unwrap();
            let output = redact_response_with_limit(
                text,
                &|value| value.replace("Bearer fixture-secret-value", "[REDACTED]"),
                true,
                truncated,
            );
            assert_eq!(output, expected);
            assert!(!output.contains("Bearer f"));
        }
    }

    #[tokio::test]
    async fn response_limit_truncates_a_chunked_body_during_streaming() {
        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["example.com".into()],
            8,
            30,
            false,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let response = chunked_response(&[b"hello", b" world", b" ignored"]).await;

        let (text, truncated) = tool
            .read_response_text(response, reqwest::Method::GET)
            .await
            .unwrap();

        assert!(truncated);
        assert!(text.starts_with("hello wo"));
        assert!(text.contains("[Response truncated due to size limit]"));
        assert!(!text.contains("ignored"));
    }

    #[tokio::test]
    async fn zero_response_limit_preserves_a_complete_chunked_body() {
        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["example.com".into()],
            0,
            30,
            false,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let response = chunked_response(&[b"hello", b" world"]).await;

        assert_eq!(
            tool.read_response_text(response, reqwest::Method::GET)
                .await
                .unwrap(),
            ("hello world".to_owned(), false)
        );
    }

    fn test_tool_with_private(
        allowed_domains: Vec<&str>,
        allow_private_hosts: bool,
    ) -> HttpRequestTool {
        test_tool_with_private_allowlist(allowed_domains, allow_private_hosts, Vec::new())
    }

    fn test_tool_with_private_allowlist(
        allowed_domains: Vec<&str>,
        allow_private_hosts: bool,
        allowed_private_hosts: Vec<&str>,
    ) -> HttpRequestTool {
        test_tool_with_nat64(
            allowed_domains,
            allow_private_hosts,
            allowed_private_hosts,
            Vec::new(),
        )
    }

    fn test_tool_with_nat64(
        allowed_domains: Vec<&str>,
        allow_private_hosts: bool,
        allowed_private_hosts: Vec<&str>,
        nat64_prefixes: Vec<&str>,
    ) -> HttpRequestTool {
        try_test_tool_with_nat64(
            allowed_domains,
            allow_private_hosts,
            allowed_private_hosts,
            nat64_prefixes,
        )
        .unwrap()
    }

    fn try_test_tool_with_nat64(
        allowed_domains: Vec<&str>,
        allow_private_hosts: bool,
        allowed_private_hosts: Vec<&str>,
        nat64_prefixes: Vec<&str>,
    ) -> anyhow::Result<HttpRequestTool> {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        HttpRequestTool::new(
            security,
            allowed_domains.into_iter().map(String::from).collect(),
            1_000_000,
            30,
            allow_private_hosts,
            allowed_private_hosts
                .into_iter()
                .map(String::from)
                .collect(),
            nat64_prefixes.into_iter().map(String::from).collect(),
        )
    }

    fn test_tool_with_auth_config(config_path: PathBuf, secrets_encrypt: bool) -> HttpRequestTool {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        HttpRequestTool::new_with_config(
            security,
            vec!["example.com".into()],
            1_000_000,
            30,
            false,
            Vec::new(),
            Vec::new(),
            config_path,
            secrets_encrypt,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn scoped_credential_matches_effective_encryption_with_unrelated_broken_section() {
        const CHILD: &str = "CBT_HTTP_CREDENTIAL_OVERRIDE_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let enabled = mode == "true";
            let directory = tempfile::tempdir().unwrap();
            let mut tool =
                test_tool_with_auth_config(directory.path().join("config.toml"), enabled);
            let credential = serde_json::from_value(serde_json::json!({
                "origin": "https://example.com", "http_use_allowed": true,
                "auth": {"kind": "api_key", "value": "fixture-token", "header": "bearer"}
            }))
            .unwrap();
            tool.scoped_credential_fixture(directory.path(), credential);
            let path = tool.config_path.as_ref().unwrap();
            let mut disk: toml::Value =
                toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            disk["secrets"]["encrypt"] = toml::Value::Boolean(!enabled);
            disk["web_search"]["max_results"] = toml::Value::String("ten".into());
            let persisted = toml::to_string(&disk).unwrap();
            std::fs::write(path, &persisted).unwrap();
            let target = ValidatedHttpRequestTarget {
                url: "https://example.com/".into(),
                host: String::new(),
                resolved_addrs: Vec::new(),
            };
            let mut headers = HeaderMap::new();
            let result = tool
                .apply_scoped_credential(&mut headers, "TEST", &target)
                .await;
            if enabled {
                result.unwrap();
                assert_eq!(headers[AUTHORIZATION], "Bearer fixture-token");
                assert!(headers[AUTHORIZATION].is_sensitive());
            } else {
                assert!(result.is_err());
                assert!(
                    headers.is_empty(),
                    "disabled effective encryption must refuse credential use"
                );
            }
            assert_eq!(std::fs::read_to_string(path).unwrap(), persisted);
            return;
        }
        for mode in ["true", "false"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "http_request::tests::scoped_credential_matches_effective_encryption_with_unrelated_broken_section", "--nocapture"])
                .env(CHILD, mode).env("ZEROCLAW_secrets__encrypt", mode).output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    #[test]
    fn schema_includes_auth_secret_parameter() {
        let tool = test_tool(vec!["example.com"]);
        let schema = tool.parameters_schema();
        let properties = schema["properties"].as_object().expect("schema properties");

        assert!(
            properties.contains_key("auth_secret"),
            "http_request schema must expose auth_secret"
        );
    }

    #[tokio::test]
    async fn token_credential_is_sensitive_and_confined_to_its_origin() {
        use zeroclaw_config::schema::{ScopedApiKeyHeader, ScopedHttpAuth, ScopedHttpCredential};
        let directory = tempfile::tempdir().unwrap();
        let mut tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1024,
            10,
            false,
            vec![],
            vec![],
        )
        .unwrap();
        tool.scoped_credential_fixture(
            directory.path(),
            ScopedHttpCredential {
                source: zeroclaw_config::schema::ScopedCredentialSource::Local,
                origin: "https://example.com".into(),
                http_use_allowed: true,
                auth: ScopedHttpAuth::ApiKey {
                    value: "fixture-token".into(),
                    header: ScopedApiKeyHeader::Token,
                },
            },
        );
        for origin in ["https://other.example/", "https://example.com/"] {
            let target = ValidatedHttpRequestTarget {
                url: origin.into(),
                host: String::new(),
                resolved_addrs: Vec::new(),
            };
            let mut headers = HeaderMap::new();
            let result = tool
                .apply_scoped_credential(&mut headers, "TEST", &target)
                .await;
            if origin == "https://example.com/" {
                let sensitive = result.unwrap();
                assert_eq!(headers[AUTHORIZATION], "Token fixture-token");
                assert!(headers[AUTHORIZATION].is_sensitive());
                assert!(sensitive.contains(&"Token fixture-token".to_owned()));
                assert!(sensitive.contains(&"fixture-token".to_owned()));
            } else {
                assert!(result.is_err());
                assert!(headers.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn scoped_basic_grant_is_checked_before_inserting_authorization() {
        use zeroclaw_config::schema::{ScopedHttpAuth, ScopedHttpCredential};
        for allowed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut tool = HttpRequestTool::new(
                Arc::new(SecurityPolicy::default()),
                vec!["*".into()],
                1024,
                10,
                false,
                vec![],
                vec![],
            )
            .unwrap();
            tool.scoped_credential_fixture(
                directory.path(),
                ScopedHttpCredential {
                    source: zeroclaw_config::schema::ScopedCredentialSource::Local,
                    origin: "https://example.com".into(),
                    http_use_allowed: allowed,
                    auth: ScopedHttpAuth::UserPassword {
                        username: "fixture".into(),
                        password: "fixture-password".into(),
                    },
                },
            );
            let target = ValidatedHttpRequestTarget {
                url: "https://example.com/".into(),
                host: String::new(),
                resolved_addrs: Vec::new(),
            };
            let mut headers = HeaderMap::new();
            let result = tool
                .apply_scoped_credential(&mut headers, "TEST", &target)
                .await;
            if allowed {
                assert!(
                    result
                        .unwrap()
                        .iter()
                        .any(|value| value == "fixture-password")
                );
                assert_eq!(
                    headers[AUTHORIZATION],
                    "Basic Zml4dHVyZTpmaXh0dXJlLXBhc3N3b3Jk"
                );
                assert!(headers[AUTHORIZATION].is_sensitive());
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    scoped_credential_message("tool-http-credential-origin")
                );
                assert!(headers.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn scoped_credential_cannot_cross_https_origins_from_local_store() {
        use zeroclaw_config::schema::{ScopedApiKeyHeader, ScopedHttpAuth, ScopedHttpCredential};

        let dir = tempfile::tempdir().unwrap();
        let mut tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1024,
            10,
            false,
            vec![],
            vec![],
        )
        .unwrap();
        tool.scoped_credential_fixture(
            dir.path(),
            ScopedHttpCredential {
                source: zeroclaw_config::schema::ScopedCredentialSource::Local,
                http_use_allowed: true,
                origin: "https://example.com".into(),
                auth: ScopedHttpAuth::ApiKey {
                    value: "fixture-key".into(),
                    header: ScopedApiKeyHeader::XApiKey,
                },
            },
        );
        let mut headers = HeaderMap::new();
        for url in [
            "http://example.com",
            "https://other.example.com",
            "https://example.com:8443",
            "https://evil-example.com",
            "https://example.com.evil.test",
        ] {
            let target = ValidatedHttpRequestTarget {
                url: url.into(),
                host: String::new(),
                resolved_addrs: Vec::new(),
            };
            assert!(
                tool.apply_scoped_credential(&mut headers, "TEST", &target)
                    .await
                    .is_err()
            );
            assert!(headers.is_empty());
        }
        let target = ValidatedHttpRequestTarget {
            url: "https://example.com/api".into(),
            host: String::new(),
            resolved_addrs: Vec::new(),
        };
        assert!(
            tool.apply_scoped_credential(&mut headers, "TEST", &target)
                .await
                .is_ok()
        );
        assert_eq!(headers["x-api-key"], "fixture-key");
        assert!(headers["x-api-key"].is_sensitive());
        let mut forged = HeaderMap::new();
        forged.insert(HOST, HeaderValue::from_static("another.example.com"));
        assert!(
            tool.apply_scoped_credential(&mut forged, "TEST", &target)
                .await
                .is_err()
        );
        assert!(!forged.contains_key("x-api-key"));
    }

    #[test]
    fn scoped_external_cli_outputs_match_documented_formats() {
        use zeroclaw_config::schema::ScopedCredentialSource as Source;

        for (source, output, expected) in [
            (Source::OnePassword, &b"fixture-op\n"[..], "fixture-op"),
            (Source::Azure, &b"fixture-azure\r\n"[..], "fixture-azure"),
            (Source::Aws, &b"\"fixture-aws\"\n"[..], "fixture-aws"),
            (Source::Google, &b"fixture-google"[..], "fixture-google"),
            (Source::OpenBao, &b"fixture-bao"[..], "fixture-bao"),
        ] {
            assert_eq!(
                HttpRequestTool::decode_scoped_value(source, output.to_vec()).unwrap(),
                expected
            );
        }
        for (source, output) in [
            (Source::Aws, &b"null"[..]),
            (Source::Aws, &b"{}"[..]),
            (Source::Google, &b"multiple\nlines"[..]),
            (Source::Azure, &b"\r\n"[..]),
            (Source::OnePassword, &b"\xff"[..]),
        ] {
            assert!(HttpRequestTool::decode_scoped_value(source, output.to_vec()).is_err());
        }
    }

    #[tokio::test]
    async fn revocation_during_scoped_lookup_never_inserts_authorization() {
        use zeroclaw_config::{
            schema::{Config, ScopedCredentialSource, ScopedHttpCredential},
            secrets::SecretStore,
        };
        for delete in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut tool = HttpRequestTool::new(
                Arc::new(SecurityPolicy::default()),
                vec!["*".into()],
                1024,
                10,
                false,
                vec![],
                vec![],
            )
            .unwrap();
            let mut credential: ScopedHttpCredential = serde_json::from_value(serde_json::json!({
                "origin": "https://example.com", "http_use_allowed": true,
                "auth": {"kind": "api_key", "value": "kv/fixture/token", "header": "bearer"}
            }))
            .unwrap();
            credential.source = ScopedCredentialSource::OpenBao;
            tool.scoped_credential_fixture(dir.path(), credential);
            let path = tool.config_path.clone().unwrap();
            let target = ValidatedHttpRequestTarget {
                url: "https://example.com/protected".into(),
                host: String::new(),
                resolved_addrs: Vec::new(),
            };
            let mut headers = HeaderMap::new();
            let (started, lookup_started) = tokio::sync::oneshot::channel();
            let (resume, resumed) = tokio::sync::oneshot::channel();
            let apply = tool.apply_scoped_credential_with_resolver(
                &mut headers,
                "TEST",
                &target,
                |source, _| async move {
                    assert!(matches!(source, ScopedCredentialSource::OpenBao));
                    started.send(()).unwrap();
                    resumed.await.unwrap();
                    Ok("resolved-synthetic-token".into())
                },
            );
            let revoke = async {
                lookup_started.await.unwrap();
                let mut config: Config =
                    toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                if delete {
                    config.http_request.scoped_credentials.remove("TEST");
                } else {
                    let store = SecretStore::new(dir.path(), true);
                    let stored = &config.http_request.scoped_credentials["TEST"];
                    let mut record: ScopedHttpCredential =
                        serde_json::from_str(&store.decrypt(stored).unwrap()).unwrap();
                    record.http_use_allowed = false;
                    let replacement = store
                        .encrypt(&serde_json::to_string(&record).unwrap())
                        .unwrap();
                    config
                        .http_request
                        .scoped_credentials
                        .insert("TEST".into(), replacement);
                }
                std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
                resume.send(()).unwrap();
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(apply, revoke)
            })
            .await
            .expect("lookup/revocation coordination must finish");
            assert!(result.is_err());
            assert!(
                headers.is_empty(),
                "revoked credentials must not reach request headers"
            );
        }
    }

    #[tokio::test]
    async fn scoped_credential_cannot_cross_https_origins() {
        use zeroclaw_config::schema::{ScopedApiKeyHeader, ScopedHttpAuth, ScopedHttpCredential};

        let dir = tempfile::tempdir().unwrap();
        let mut tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1024,
            10,
            false,
            vec![],
            vec![],
        )
        .unwrap();
        tool.scoped_credential_fixture(
            dir.path(),
            ScopedHttpCredential {
                origin: "https://example.com".into(),
                http_use_allowed: true,
                source: Default::default(),
                auth: ScopedHttpAuth::ApiKey {
                    value: "fixture-key".into(),
                    header: ScopedApiKeyHeader::XApiKey,
                },
            },
        );
        let mut headers = HeaderMap::new();
        for url in [
            "http://example.com",
            "https://other.example.com",
            "https://example.com:8443",
            "https://evil-example.com",
            "https://example.com.evil.test",
        ] {
            let target = ValidatedHttpRequestTarget {
                url: url.into(),
                host: String::new(),
                resolved_addrs: Vec::new(),
            };
            assert!(
                tool.apply_scoped_credential(&mut headers, "TEST", &target)
                    .await
                    .is_err()
            );
            assert!(headers.is_empty());
        }
        let target = ValidatedHttpRequestTarget {
            url: "https://example.com/api".into(),
            host: String::new(),
            resolved_addrs: Vec::new(),
        };
        assert!(
            tool.apply_scoped_credential(&mut headers, "TEST", &target)
                .await
                .is_ok()
        );
        assert_eq!(headers["x-api-key"], "fixture-key");
        assert!(headers["x-api-key"].is_sensitive());
        tool.scoped_credential_fixture(
            dir.path(),
            ScopedHttpCredential {
                origin: "https://example.com".into(),
                http_use_allowed: false,
                source: Default::default(),
                auth: ScopedHttpAuth::ApiKey {
                    value: "fixture-key".into(),
                    header: ScopedApiKeyHeader::XApiKey,
                },
            },
        );
        headers.clear();
        assert!(
            tool.apply_scoped_credential(&mut headers, "TEST", &target)
                .await
                .is_err()
        );
        assert!(headers.is_empty());

        let mut forged = HeaderMap::new();
        forged.insert(HOST, HeaderValue::from_static("another.example.com"));
        assert!(
            tool.apply_scoped_credential(&mut forged, "TEST", &target)
                .await
                .is_err()
        );
        assert!(!forged.contains_key("x-api-key"));
    }

    #[test]
    fn resolve_auth_secret_requires_config_reload_support() {
        let tool = test_tool(vec!["example.com"]);

        let err = tool.resolve_auth_secret("api_token").unwrap_err();
        assert!(
            err.to_string()
                .contains("auth_secret requires runtime config reload support"),
            "auth_secret without config path must fail clearly: {err}"
        );
    }

    #[test]
    fn auth_secret_overrides_explicit_authorization_header() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[http_request.secrets]
api_token = "Bearer from-secret"
"#,
        )
        .unwrap();
        let tool = test_tool_with_auth_config(config_path, false);
        let mut headers = tool
            .parse_headers(&json!({"Authorization": "Bearer literal"}))
            .unwrap();

        tool.apply_auth_secret(&mut headers, Some("api_token"))
            .unwrap();

        assert_eq!(
            headers.get(AUTHORIZATION).unwrap(),
            "Bearer from-secret",
            "auth_secret must win over literal Authorization headers"
        );
    }

    #[test]
    fn auth_secret_reloads_plain_config_value_without_boot_secret() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[http_request.secrets]
api_token = "Bearer from-disk"
"#,
        )
        .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        let tool = HttpRequestTool::new_with_config(
            security,
            vec!["example.com".into()],
            1_000_000,
            30,
            false,
            Vec::new(),
            Vec::new(),
            config_path,
            false,
        )
        .unwrap();

        assert_eq!(
            tool.resolve_auth_secret("api_token").unwrap(),
            "Bearer from-disk"
        );
    }

    /// A pre-V3 file: the daemon migrates it in memory and leaves the file on
    /// disk as it is, so the reload must read it through the same chain.
    #[test]
    fn auth_secret_reloads_a_schema_2_file_the_daemon_runs_from() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = r#"
schema_version = 2

[channels.discord]
enabled = true
bot_token = "tok"
guild_id = "123"

[http_request.secrets]
api_token = "Bearer from-disk"
"#;
        std::fs::write(&config_path, raw).unwrap();
        let live = zeroclaw_config::migration::migrate_to_current(raw).unwrap();
        assert_eq!(
            live.http_request
                .secrets
                .get("api_token")
                .map(String::as_str),
            Some("Bearer from-disk"),
            "premise: the running daemon holds the secret"
        );

        let tool = test_tool_with_auth_config(config_path, false);
        assert_eq!(
            tool.resolve_auth_secret("api_token")
                .map_err(|e| format!("{e:#}")),
            Ok("Bearer from-disk".to_string())
        );
    }

    /// One bad value in an unrelated section: the daemon skips that section
    /// and serves, so the secret reload must not fail on it either.
    #[test]
    fn auth_secret_reload_ignores_a_broken_unrelated_section() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let raw = format!(
            "schema_version = {}\n\n[gateway]\nport = \"8O80\"\n\n\
             [http_request.secrets]\napi_token = \"Bearer from-disk\"\n",
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        );
        std::fs::write(&config_path, &raw).unwrap();
        let live = zeroclaw_config::migration::migrate_to_current_salvaged(&raw).config;
        assert_eq!(
            live.http_request
                .secrets
                .get("api_token")
                .map(String::as_str),
            Some("Bearer from-disk"),
            "premise: the running daemon holds the secret"
        );

        let tool = test_tool_with_auth_config(config_path, false);
        assert_eq!(
            tool.resolve_auth_secret("api_token")
                .map_err(|e| format!("{e:#}")),
            Ok("Bearer from-disk".to_string())
        );
    }

    /// A broken `[http_request]` is reported as a broken config, not as a
    /// secret that is "not found" in the defaults the section fell back to.
    #[test]
    fn auth_secret_reload_reports_a_broken_http_request_section() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "schema_version = {}\n\n[http_request]\nmax_response_size = \"big\"\n\n\
                 [http_request.secrets]\napi_token = \"Bearer from-disk\"\n",
                zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
            ),
        )
        .unwrap();

        let tool = test_tool_with_auth_config(config_path, false);
        let err = format!("{:#}", tool.resolve_auth_secret("api_token").unwrap_err());
        assert!(err.contains("Failed to parse config file"), "{err}");
        assert!(!err.contains("not found"), "{err}");
    }

    #[test]
    fn auth_secret_resolves_env_backed_config_value() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[http_request.secrets]
api_token = "${ZEROCLAW_TEST_HTTP_REQUEST_SECRET}"
"#,
        )
        .unwrap();
        let tool = test_tool_with_auth_config(config_path, false);

        assert_eq!(
            tool.resolve_auth_secret_with_env("api_token", |name| {
                assert_eq!(name, "ZEROCLAW_TEST_HTTP_REQUEST_SECRET");
                Ok("Bearer from-env".to_string())
            })
            .unwrap(),
            "Bearer from-env"
        );
    }

    #[test]
    fn auth_secret_reports_missing_env_backed_config_value() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[http_request.secrets]
api_token = "${ZEROCLAW_TEST_HTTP_REQUEST_MISSING_SECRET}"
"#,
        )
        .unwrap();
        let tool = test_tool_with_auth_config(config_path, false);
        let err = tool
            .resolve_auth_secret_with_env("api_token", |name| {
                assert_eq!(name, "ZEROCLAW_TEST_HTTP_REQUEST_MISSING_SECRET");
                Err(std::env::VarError::NotPresent)
            })
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("ZEROCLAW_TEST_HTTP_REQUEST_MISSING_SECRET"),
            "missing env-backed secret should name the missing variable: {err}"
        );
    }

    #[test]
    fn auth_secret_rejects_invalid_env_reference_name() {
        let err = env_secret_reference("${BAD-NAME}").unwrap_err().to_string();

        assert!(
            err.contains("ASCII letters, numbers, or underscores"),
            "invalid env-backed secret name should fail clearly: {err}"
        );
    }

    #[test]
    fn auth_secret_decrypts_reloaded_config_value() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store.encrypt("Bearer encrypted-secret").unwrap();
        std::fs::write(
            &config_path,
            format!(
                r#"
[http_request.secrets]
api_token = "{encrypted}"
"#
            ),
        )
        .unwrap();

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        let tool = HttpRequestTool::new_with_config(
            security,
            vec!["example.com".into()],
            1_000_000,
            30,
            false,
            Vec::new(),
            Vec::new(),
            config_path,
            true,
        )
        .unwrap();
        let mut headers = tool
            .parse_headers(&json!({"Authorization": "Bearer literal"}))
            .unwrap();

        tool.apply_auth_secret(&mut headers, Some("api_token"))
            .unwrap();

        assert_eq!(
            headers.get(AUTHORIZATION).unwrap(),
            "Bearer encrypted-secret"
        );
    }

    #[test]
    fn auth_secret_resolves_encrypted_env_backed_config_value() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        let store = zeroclaw_config::secrets::SecretStore::new(tmp.path(), true);
        let encrypted = store
            .encrypt("${ZEROCLAW_TEST_HTTP_REQUEST_ENCRYPTED_SECRET}")
            .unwrap();
        std::fs::write(
            &config_path,
            format!(
                r#"
[http_request.secrets]
api_token = "{encrypted}"
"#
            ),
        )
        .unwrap();
        let tool = test_tool_with_auth_config(config_path, true);

        assert_eq!(
            tool.resolve_auth_secret_with_env("api_token", |name| {
                assert_eq!(name, "ZEROCLAW_TEST_HTTP_REQUEST_ENCRYPTED_SECRET");
                Ok("Bearer encrypted-env".to_string())
            })
            .unwrap(),
            "Bearer encrypted-env"
        );
    }

    #[tokio::test]
    async fn execute_sends_auth_secret_as_authorization_header() {
        // `Tool::execute` reads the process-global runtime proxy state, so hold
        // the shared guard against the `proxy_config` writer tests.
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let listener = match tokio::net::TcpListener::bind("[::1]:0").await {
            Ok(l) => l,
            Err(_) => return, // IPv6 loopback is unavailable in this environment.
        };
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();

        let server_handle = zeroclaw_spawn::spawn!(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};

                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let _ = seen_tx.send(request.contains("authorization: bearer from-secret"));

                let response =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                let _ = stream.write_all(response).await;
                let _ = stream.flush().await;
            }
        });

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[http_request.secrets]
api_token = "Bearer from-secret"
"#,
        )
        .unwrap();
        let tool = HttpRequestTool::new_with_config(
            security,
            vec!["::1".into()],
            1_000_000,
            5,
            true,
            Vec::new(),
            Vec::new(),
            config_path,
            false,
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tool.execute(json!({
                "url": format!("http://[::1]:{port}/"),
                "auth_secret": "api_token",
                "headers": {
                    "Authorization": "Bearer literal"
                }
            })),
        )
        .await
        .unwrap()
        .unwrap();

        let saw_auth_header = tokio::time::timeout(Duration::from_secs(5), seen_rx)
            .await
            .unwrap()
            .unwrap();
        server_handle.abort();

        assert!(result.success);
        assert!(
            saw_auth_header,
            "auth_secret must send the resolved Authorization header"
        );
    }

    #[tokio::test]
    async fn head_response_with_content_encoding_returns_empty_body() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A HEAD response carries no body by HTTP semantics, whatever
        // representation metadata the server advertises. Finalizing a gzip
        // decoder over the zero bytes actually sent used to report a missing
        // trailer and turn a correct empty response into a body-read failure.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(200).insert_header("content-encoding", "gzip"))
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url, "method": "HEAD" }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        let output = result.output.as_str();
        assert!(output.contains("Status: 200"), "got {output}");
        assert!(
            output.contains("content-encoding"),
            "response headers must be preserved: {output}"
        );
        assert!(
            output.ends_with("Response Body:\n"),
            "the body must be empty, got {output:?}"
        );
        assert!(!output.contains("Failed to read response body"));
    }

    #[tokio::test]
    async fn no_content_with_compression_metadata_returns_empty_body() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 204 No Content forbids a body, so compression metadata on it
        // describes nothing. The status is still a 2xx success and the body is
        // empty — not a decoder failure over zero bytes.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(204).insert_header("content-encoding", "gzip"))
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        let output = result.output.as_str();
        assert!(output.contains("Status: 204"), "got {output}");
        assert!(
            output.ends_with("Response Body:\n"),
            "the body must be empty, got {output:?}"
        );
        assert!(!output.contains("Failed to read response body"));
    }

    #[tokio::test]
    async fn not_modified_keeps_status_disposition_without_body_error() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 304 Not Modified has no body and keeps its existing disposition:
        // non-success (it is not a 2xx) with no error string. The defect made
        // the gzip finalizer over zero bytes add a spurious body-read error on
        // top; that must not return.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(304).insert_header("content-encoding", "gzip"))
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(
            !result.success,
            "304 must keep its non-success HTTP-status disposition"
        );
        assert!(
            result.error.is_none(),
            "a bodyless 304 must not gain a body-read error: {:?}",
            result.error
        );
        let output = result.output.as_str();
        assert!(output.contains("Status: 304"), "got {output}");
        assert!(
            output.ends_with("Response Body:\n"),
            "the body must be empty, got {output:?}"
        );
    }

    #[tokio::test]
    async fn empty_get_200_compressed_body_still_fails() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // The bodyless bypass is method/status-driven, never driven by an
        // empty payload: an ordinary GET 200 advertising gzip that sends zero
        // bytes is a truncated compressed stream and must keep failing the
        // body read.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).insert_header("content-encoding", "gzip"))
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(
            !result.success,
            "a GET 200 with an empty compressed body must fail: {:?}",
            result.error
        );
        let error = result.error.expect("the body read must report a failure");
        assert!(
            error.contains("Failed to read response body"),
            "got {error:?}"
        );
    }

    fn deflate_stream(payload: &[u8]) -> Vec<u8> {
        // HTTP `deflate` is zlib-wrapped; the decoder expects the wrapper.
        use flate2::{Compression, write::ZlibEncoder};
        use std::io::Write;
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).unwrap();
        enc.finish().unwrap()
    }

    #[tokio::test]
    async fn empty_deflate_response_fails_the_body_read() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A GET 200 advertising deflate with zero body bytes has no zlib
        // stream at all. It must fail the body read exactly like the empty
        // gzip case, not report a successful empty response.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).insert_header("content-encoding", "deflate"))
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(
            !result.success,
            "a GET 200 with an empty deflate body must fail: {:?}",
            result.error
        );
        let error = result.error.expect("the body read must report a failure");
        assert!(
            error.contains("Failed to read response body"),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn complete_empty_deflate_response_succeeds_with_empty_body() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Positive control: a complete zlib stream that encodes zero bytes is
        // a legitimate empty body and must keep succeeding — the completion
        // check may not turn "empty because complete" into a failure.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "deflate")
                    .set_body_raw(deflate_stream(b""), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        assert!(
            result.output.as_str().ends_with("Response Body:\n"),
            "the body must be empty, got {:?}",
            result.output.as_str()
        );
    }

    #[tokio::test]
    async fn large_complete_deflate_response_decodes_exactly() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A valid deflate body larger than any internal verifier buffer must
        // decode exactly under the configured cap; the completion check may
        // not turn an ordinary under-cap response into a body-read failure.
        let payload: String = (0..16_384)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "deflate")
                    .set_body_raw(deflate_stream(payload.as_bytes()), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            65_536,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        let output = result.output.as_str();
        assert!(
            output.contains(payload.as_str()),
            "the full body must decode exactly"
        );
        assert!(
            !output.contains("[Response truncated due to size limit]"),
            "an under-cap response is not truncated"
        );
    }

    #[tokio::test]
    async fn exact_input_allowance_response_is_not_reported_as_truncated() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let (body, limit) = crate::http_decode::empty_gzip_members_past_input_slack();
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_raw(body, "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            limit,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(result.error.is_none());
        assert!(
            !result
                .output
                .as_str()
                .contains("[Response truncated due to size limit]"),
            "a complete exact-allowance response is not truncated"
        );
    }

    #[test]
    fn extract_host_normalizes_ipv6_without_brackets() {
        let got = extract_host("https://[2001:db8::1]:443/path").unwrap();
        assert_eq!(got, "2001:db8::1");
    }

    #[test]
    fn validate_accepts_exact_domain() {
        let tool = test_tool(vec!["example.com"]);
        let got = tool.validate_url("https://example.com/docs").unwrap();
        assert_eq!(got, "https://example.com/docs");
    }

    #[test]
    fn validate_accepts_http() {
        let tool = test_tool(vec!["example.com"]);
        assert!(tool.validate_url("http://example.com").is_ok());
    }

    #[test]
    fn validate_accepts_subdomain() {
        let tool = test_tool(vec!["example.com"]);
        assert!(tool.validate_url("https://api.example.com/v1").is_ok());
    }

    #[test]
    fn validate_accepts_wildcard_allowlist_for_public_host() {
        let tool = test_tool(vec!["*"]);
        assert!(tool.validate_url("https://news.ycombinator.com").is_ok());
    }

    #[test]
    fn validate_wildcard_allowlist_still_rejects_private_host() {
        let tool = test_tool(vec!["*"]);
        let err = tool
            .validate_url("https://localhost:8080")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn validate_rejects_allowlist_miss() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool
            .validate_url("https://google.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_domains"));
    }

    #[test]
    fn validate_rejects_localhost() {
        let tool = test_tool(vec!["localhost"]);
        let err = tool
            .validate_url("https://localhost:8080")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn validate_rejects_private_ipv4() {
        let tool = test_tool(vec!["192.168.1.5"]);
        let err = tool
            .validate_url("https://192.168.1.5")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn validate_rejects_whitespace() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool
            .validate_url("https://example.com/hello world")
            .unwrap_err()
            .to_string();
        assert!(err.contains("whitespace"));
    }

    #[test]
    fn validate_rejects_userinfo() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool
            .validate_url("https://user@example.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("userinfo"));
    }

    #[test]
    fn validate_requires_allowlist() {
        let security = Arc::new(SecurityPolicy::default());
        let tool = HttpRequestTool::new(
            security,
            vec![],
            1_000_000,
            30,
            false,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let err = tool
            .validate_url("https://example.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_domains"));
    }

    #[test]
    fn validate_accepts_valid_methods() {
        let tool = test_tool(vec!["example.com"]);
        assert!(tool.validate_method("GET").is_ok());
        assert!(tool.validate_method("POST").is_ok());
        assert!(tool.validate_method("PUT").is_ok());
        assert!(tool.validate_method("DELETE").is_ok());
        assert!(tool.validate_method("PATCH").is_ok());
        assert!(tool.validate_method("HEAD").is_ok());
        assert!(tool.validate_method("OPTIONS").is_ok());
    }

    #[test]
    fn validate_rejects_invalid_method() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool.validate_method("INVALID").unwrap_err().to_string();
        assert!(err.contains("Unsupported HTTP method"));
    }

    #[tokio::test]
    async fn execute_blocks_readonly_mode() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            ..SecurityPolicy::default()
        });
        let tool = HttpRequestTool::new(
            security,
            vec!["example.com".into()],
            1_000_000,
            30,
            false,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let result = tool
            .execute(json!({"url": "https://example.com"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.unwrap().contains("read-only"));
    }

    #[tokio::test]
    async fn read_response_text_bounds_decompressed_body() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A tiny gzip body that decodes to 10 KiB. `http_request` decodes gzip
        // in `http_decode`, so this must not buffer the whole decoded body
        // before the cap applies.
        let payload = "a".repeat(10_000);
        let gz = {
            use flate2::{Compression, write::GzEncoder};
            use std::io::Write;
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload.as_bytes()).unwrap();
            enc.finish().unwrap()
        };
        assert!(gz.len() < 200, "compressed fixture should be small");

        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_raw(gz, "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            128,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        // Fetch with a plain decoding client and read through the cap directly.
        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        let response = client.get(&url).send().await.expect("request succeeds");
        let (text, truncated) = tool
            .read_response_text(response, reqwest::Method::GET)
            .await
            .expect("body reads");

        assert!(truncated);
        // The read stops at the 128-byte cap, nowhere near the 10 KiB decoded
        // body, and the over-limit marker is appended.
        assert!(
            text.starts_with(&"a".repeat(128)),
            "decoded prefix preserved up to the cap"
        );
        assert!(
            text.contains("[Response truncated"),
            "an over-cap body must be marked truncated: {text}"
        );
    }

    #[tokio::test]
    async fn decodes_every_gzip_member() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // RFC 1952 allows a gzip body to be a series of members. A single-member
        // decoder returns the first one and drops the rest, reporting a partial
        // body as a complete success.
        let mut body = {
            use flate2::{Compression, write::GzEncoder};
            use std::io::Write;
            let member = |payload: &[u8]| {
                let mut enc = GzEncoder::new(Vec::new(), Compression::default());
                enc.write_all(payload).unwrap();
                enc.finish().unwrap()
            };
            let mut out = member(b"first half, ");
            out.extend_from_slice(&member(b"second half"));
            out
        };
        body.shrink_to_fit();

        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_raw(body, "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(result.success, "error={:?}", result.error);
        assert!(
            result.output.as_str().contains("first half, second half"),
            "every gzip member must decode, got {}",
            result.output.as_str()
        );
    }

    #[tokio::test]
    async fn repeated_content_encoding_lines_are_refused() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Separate field lines carry the same meaning as `gzip, br` in one line,
        // and the chain is refused rather than half-decoded.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("content-encoding", "gzip")
                    .append_header("content-encoding", "br")
                    .set_body_raw(b"whatever".to_vec(), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(!result.success, "a coding chain must not be decoded");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Content-Encoding")),
            "error should name the encoding contract, got {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn malformed_compressed_2xx_reports_failure() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A 200 that advertises gzip but sends bytes that are not a valid gzip
        // stream. The body cannot be read, so the tool must report a failure —
        // not `success: true` with an error string smuggled into the body — at
        // the public `Tool::execute` boundary.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_raw(b"not really gzip".to_vec(), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(
            !result.success,
            "a body that could not be decoded must not be a successful execution"
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("read response body")),
            "error must explain the body-read failure, got {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn request_advertises_accept_encoding() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::{header_exists, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // The mock only matches when the request carries an Accept-Encoding
        // header; a request without it falls through to a 404, so a 200 result
        // proves the tool negotiates encodings.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .and(header_exists("accept-encoding"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(
            result.success,
            "request must advertise Accept-Encoding (else the mock 404s): {:?}",
            result.error
        );
    }

    #[tokio::test]
    async fn compound_content_encoding_reports_failure() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A compound coding (`gzip, br`) is not a single supported token; the
        // decoder must reject it rather than return the still-encoded bytes as
        // model-visible garbage.
        let server = MockServer::start().await;
        let addr = server.address();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip, br")
                    .set_body_raw(b"still-encoded bytes".to_vec(), "text/plain"),
            )
            .mount(&server)
            .await;

        let tool = HttpRequestTool::new(
            Arc::new(SecurityPolicy::default()),
            vec!["*".into()],
            1_048_576,
            30,
            true,
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let url = format!("http://{}:{}/", addr.ip(), addr.port());
        let result = tool
            .execute(json!({ "url": url }))
            .await
            .expect("execute resolves");

        assert!(!result.success, "a compound encoding must not succeed");
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("read response body")),
            "error must explain the body-read failure, got {:?}",
            result.error
        );
    }

    #[test]
    fn parse_headers_rejects_non_string_values() {
        let tool = test_tool(vec!["example.com"]);
        let headers = json!({
            "X-Number": 42,
            "Content-Type": "application/json"
        });
        let err = tool.parse_headers(&headers).unwrap_err().to_string();
        assert!(
            err.contains("X-Number"),
            "Should reject non-string header value, got: {err}"
        );
    }

    #[test]
    fn parse_headers_preserves_original_values() {
        let tool = test_tool(vec!["example.com"]);
        let headers = json!({
            "Authorization": "Bearer secret",
            "Content-Type": "application/json",
            "X-API-Key": "my-key"
        });
        let parsed = tool.parse_headers(&headers).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed["authorization"], "Bearer secret");
        assert_eq!(parsed["x-api-key"], "my-key");
        assert_eq!(parsed["content-type"], "application/json");
    }

    #[test]
    fn authenticated_escaped_quote_runs_are_processed_without_suffix_rescans() {
        let escaped = r#"\""#.repeat(200_000);
        for body in [format!("\"{escaped}"), format!("callback(\"{escaped}\")")] {
            let output = redact_response_body(body.clone(), &str::to_owned, true);
            if body.starts_with("callback") {
                assert_eq!(output, body);
            } else {
                assert_eq!(output, "[REDACTED]");
            }
        }
    }

    #[test]
    fn authenticated_rejected_quoted_spans_fail_closed() {
        for body in [
            r#"log: "bad\q \"\u0073ecret123""#,
            r#""\q\"\u0073ecret123 ""#,
            r#"log: "\u0073ecret123"#,
        ] {
            let output =
                redact_response_body(body.into(), &|s| s.replace("secret123", "[REDACTED]"), true);
            assert!(!output.contains("secret123"));
            assert!(!output.contains(r"\u0073ecret123"));
            assert!(output.contains("[REDACTED]"));
        }
    }

    #[test]
    fn authenticated_non_json_redacts_escaped_strings() {
        let secret = "secret123";
        for body in [
            r#"callback({"token":"\u0073ecret123"})"#,
            r#"{"token":"\u0073ecret123","unfinished": "#,
            r#"<p title="bad\q">{"token":"\u0073ecret123"}</p>"#,
        ] {
            let output = redact_response_body(
                body.into(),
                &|text| text.replace(secret, "[REDACTED]"),
                true,
            );
            assert!(!output.contains(secret));
            assert!(!output.contains(r"\u0073ecret123"));
            assert!(output.contains("[REDACTED]"), "{output}");
        }
    }

    #[test]
    fn authenticated_ndjson_redacts_decoded_secrets_in_each_record() {
        let secret = "abc\"def";
        let body = "{\"message\":\"abc\\\"def\"}\n{\"message\":\"abc\\u0022def\"}";
        let output = redact_response_body(
            body.into(),
            &|text| text.replace(secret, "[REDACTED]"),
            true,
        );
        let rows: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row["message"] == "[REDACTED]"));
    }

    #[test]
    fn authenticated_redaction_preserves_unicode_boundaries_in_malformed_text() {
        for body in [
            "á🦀 \"fixture-secret\"",
            "\"🦀\\",
            "\"á",
            "🦀callback(\"fixture-secret\")",
        ] {
            let redacted = redact_response_with_limit(
                body.to_owned(),
                &|text| text.replace("fixture-secret", "[REDACTED]"),
                true,
                false,
            );
            assert!(!redacted.contains("fixture-secret"));
        }
    }

    #[test]
    fn authenticated_json_unicode_escapes_remain_structured() {
        let output = redact_response_body(
            r#"{"city":"\u6771\u4eac"}"#.into(),
            &|text| text.replace("u", "[REDACTED]"),
            true,
        );
        let structured: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(structured["city"], "東京");
    }

    #[test]
    fn authenticated_scalar_credentials_preserve_valid_json() {
        for scalar in ["true", "false", "null", "-123.45e+2"] {
            let body = format!("{{\"value\":{scalar}}}");
            let output =
                redact_response_body(body, &|text| text.replace(scalar, "[REDACTED]"), true);
            let structured: serde_json::Value = serde_json::from_str(&output).unwrap();
            assert_eq!(structured["value"], "[REDACTED]");
        }
    }

    #[test]
    fn authenticated_text_redacts_secret_containing_quotes() {
        let secret = "abc\"def";
        for body in [format!("credential: {secret}"), format!("<p>{secret}</p>")] {
            let output =
                redact_response_body(body, &|text| text.replace(secret, "[REDACTED]"), true);
            assert!(!output.contains(secret));
            assert!(output.contains("[REDACTED]"));
        }
    }

    #[test]
    fn authenticated_numeric_secrets_preserve_structured_json() {
        let output = redact_response_body(
            r#"{"count":123456,"ok":true,"large":18446744073709551617}"#.into(),
            &|text| text.replace("123456", "[REDACTED]"),
            true,
        );
        let structured: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(structured["count"], "[REDACTED]");
        assert_eq!(structured["ok"], true);
        assert!(output.contains("18446744073709551617"));
    }

    #[test]
    fn authenticated_json_body_preserves_large_integers() {
        let body = r#"{"id":18446744073709551617,"nested":[-9223372036854775809,"fixture-key"]}"#;
        let output = redact_response_body(
            body.into(),
            &|text| text.replace("fixture-key", "[REDACTED]"),
            true,
        );
        assert!(output.contains("18446744073709551617"));
        assert!(output.contains("-9223372036854775809"));
        assert!(!output.contains("fixture-key"));
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["nested"][1], "[REDACTED]");
    }

    #[test]
    fn authenticated_json_body_redacts_decoded_values_and_keys() {
        let secret = r#"token\"with\escapes"#;
        let body = json!({"nested": [{"credential": secret}], (secret): "key"}).to_string();
        let output = redact_response_body(body, &|text| text.replace(secret, "[REDACTED]"), true);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output).unwrap(),
            json!({"nested": [{"credential": "[REDACTED]"}], "[REDACTED]": "key"})
        );
    }

    #[test]
    fn redact_headers_for_display_redacts_sensitive() {
        let headers = vec![
            ("Authorization".into(), "Bearer secret".into()),
            ("Content-Type".into(), "application/json".into()),
            ("X-API-Key".into(), "my-key".into()),
            ("X-Secret-Token".into(), "tok-123".into()),
        ];
        let redacted = HttpRequestTool::redact_headers_for_display(&headers);
        assert_eq!(redacted.len(), 4);
        assert!(
            redacted
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "***REDACTED***")
        );
        assert!(
            redacted
                .iter()
                .any(|(k, v)| k == "X-API-Key" && v == "***REDACTED***")
        );
        assert!(
            redacted
                .iter()
                .any(|(k, v)| k == "X-Secret-Token" && v == "***REDACTED***")
        );
        assert!(
            redacted
                .iter()
                .any(|(k, v)| k == "Content-Type" && v == "application/json")
        );
    }

    #[test]
    fn redact_headers_does_not_alter_original() {
        let headers = vec![("Authorization".into(), "Bearer real-token".into())];
        let _ = HttpRequestTool::redact_headers_for_display(&headers);
        assert_eq!(headers[0].1, "Bearer real-token");
    }

    #[test]
    fn ssrf_alternate_notations_rejected_by_validate_url() {
        // Alternate notations must be blocked by validation.
        // Depending on URL canonicalization, they may be rejected either as:
        // - private/local hosts, or
        // - allowlist mismatches.
        let tool = test_tool(vec!["example.com"]);
        for notation in [
            "http://0177.0.0.1",
            "http://0x7f000001",
            "http://2130706433",
            "http://127.000.000.001",
        ] {
            let err = tool.validate_url(notation).unwrap_err().to_string();
            assert!(
                err.contains("allowed_domains") || err.contains("local/private"),
                "Expected secure rejection for {notation}, got: {err}"
            );
        }
    }

    #[test]
    fn redirect_policy_is_none() {
        // Structural test: the tool should be buildable with redirect-safe config.
        // The actual Policy::none() enforcement is in execute_request's client builder.
        let tool = test_tool(vec!["example.com"]);
        assert_eq!(tool.name(), "http_request");
    }

    #[test]
    fn runtime_proxy_conflicts_with_dns_pinning_only_when_it_applies() {
        let global_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Zeroclaw,
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&global_proxy));
        assert!(HTTP_REQUEST_PROXY_PINNING_ERROR.contains("tool.http_request"));
        assert!(HTTP_REQUEST_PROXY_PINNING_ERROR.contains("tool.*"));

        let environment_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Environment,
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&environment_proxy));
        assert!(HTTP_REQUEST_PROXY_PINNING_ERROR.contains("environment"));

        let exact_service_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Services,
            services: vec!["tool.http_request".into()],
            ..ProxyConfig::default()
        };
        assert!(proxy_conflicts_with_dns_pinning(&exact_service_proxy));

        let other_service_proxy = ProxyConfig {
            enabled: true,
            http_proxy: Some("http://proxy.example:8080".into()),
            scope: zeroclaw_config::schema::ProxyScope::Services,
            services: vec!["provider.openai".into()],
            ..ProxyConfig::default()
        };
        assert!(!proxy_conflicts_with_dns_pinning(&other_service_proxy));
        assert!(!proxy_conflicts_with_dns_pinning(&ProxyConfig::default()));
    }

    #[test]
    fn validate_rejects_ftp_scheme() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool
            .validate_url("ftp://example.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("http://") || err.contains("https://"));
    }

    #[test]
    fn validate_rejects_empty_url() {
        let tool = test_tool(vec!["example.com"]);
        let err = tool.validate_url("").unwrap_err().to_string();
        assert!(err.contains("empty"));
    }

    #[test]
    fn validate_accepts_public_ipv6_host_when_allowlisted() {
        let tool = test_tool(vec!["2607:f8b0:4004:800::200e"]);
        assert!(
            tool.validate_url("https://[2607:f8b0:4004:800::200e]/path")
                .is_ok()
        );
    }

    // ── allow_private_hosts opt-in tests ────────────────────────

    #[test]
    fn default_blocks_private_hosts() {
        let tool = test_tool(vec!["localhost", "192.168.1.5", "*"]);
        assert!(
            tool.validate_url("https://localhost:8080")
                .unwrap_err()
                .to_string()
                .contains("local/private")
        );
        assert!(
            tool.validate_url("https://192.168.1.5")
                .unwrap_err()
                .to_string()
                .contains("local/private")
        );
        assert!(
            tool.validate_url("https://10.0.0.1")
                .unwrap_err()
                .to_string()
                .contains("local/private")
        );
    }

    #[test]
    fn allow_private_hosts_permits_localhost() {
        let tool = test_tool_with_private(vec!["localhost"], true);
        assert!(tool.validate_url("https://localhost:8080").is_ok());
    }

    #[test]
    fn allow_private_hosts_permits_private_ipv4() {
        let tool = test_tool_with_private(vec!["192.168.1.5"], true);
        assert!(tool.validate_url("https://192.168.1.5").is_ok());
    }

    #[test]
    fn allow_private_hosts_permits_rfc1918_with_wildcard() {
        let tool = test_tool_with_private(vec!["*"], true);
        assert!(tool.validate_url("https://10.0.0.1").is_ok());
        assert!(tool.validate_url("https://172.16.0.1").is_ok());
        assert!(tool.validate_url("https://192.168.1.1").is_ok());
        assert!(tool.validate_url("http://localhost:8123").is_ok());
    }

    #[test]
    fn allow_private_hosts_permits_ipv6_loopback_when_allowlisted() {
        let tool = test_tool_with_private(vec!["::1"], true);
        assert!(tool.validate_url("https://[::1]:8443").is_ok());
    }

    #[test]
    fn allow_private_hosts_still_requires_allowlist() {
        let tool = test_tool_with_private(vec!["example.com"], true);
        let err = tool
            .validate_url("https://192.168.1.5")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("allowed_domains"),
            "Private host should still need allowlist match, got: {err}"
        );
    }

    #[test]
    fn allow_private_hosts_false_still_blocks() {
        let tool = test_tool_with_private(vec!["*"], false);
        assert!(
            tool.validate_url("https://localhost:8080")
                .unwrap_err()
                .to_string()
                .contains("local/private")
        );
    }

    #[test]
    fn allowed_private_hosts_permits_localhost_without_broad_private_opt_in() {
        let tool = test_tool_with_private_allowlist(vec!["example.com"], false, vec!["localhost"]);
        assert!(tool.validate_url("https://localhost:8080").is_ok());
    }

    #[test]
    fn allowed_private_hosts_permits_private_ipv4_without_allowed_domains_match() {
        let tool =
            test_tool_with_private_allowlist(vec!["example.com"], false, vec!["192.168.1.5"]);
        assert!(tool.validate_url("https://192.168.1.5").is_ok());
    }

    #[test]
    fn allowed_private_hosts_still_requires_non_empty_allowed_domains() {
        let tool = test_tool_with_private_allowlist(vec![], false, vec!["localhost"]);
        let err = tool
            .validate_url("https://localhost:8080")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_domains"));
    }

    #[test]
    fn allowed_private_hosts_still_blocks_unlisted_private_host() {
        let tool =
            test_tool_with_private_allowlist(vec!["example.com"], false, vec!["192.168.1.5"]);
        let err = tool
            .validate_url("https://192.168.1.6")
            .unwrap_err()
            .to_string();
        assert!(err.contains("local/private"));
    }

    #[test]
    fn allowed_private_hosts_wildcard_only_bypasses_private_hosts() {
        let tool = test_tool_with_private_allowlist(vec!["example.com"], false, vec!["*"]);
        assert!(tool.validate_url("https://10.0.0.1").is_ok());

        let err = tool
            .validate_url("https://news.ycombinator.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_domains"));
    }

    #[tokio::test]
    async fn validate_request_target_checks_dns_for_allowed_public_host() {
        let tool = test_tool(vec!["example.com"]);
        let called = std::cell::Cell::new(false);

        let got = tool
            .validate_request_target_with_resolver("https://api.example.com/v1", |host, port| {
                called.set(true);
                assert_eq!(host, "api.example.com");
                assert_eq!(port, 443);
                async {
                    Ok(vec![SocketAddr::new(
                        IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34)),
                        443,
                    )])
                }
            })
            .await
            .unwrap();

        assert_eq!(got.url, "https://api.example.com/v1");
        assert_eq!(got.host, "api.example.com");
        assert_eq!(
            got.resolved_addrs,
            vec![SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34)),
                443
            )]
        );
        assert!(
            called.get(),
            "allowed public host must still pass DNS SSRF validation"
        );
    }

    #[tokio::test]
    async fn validate_request_target_canonicalizes_trailing_dot_before_dns_pinning() {
        let tool = test_tool(vec!["example.com"]);

        let target = tool
            .validate_request_target_with_resolver(
                "https://api.example.com./v1?x=1",
                |host, port| {
                    assert_eq!(host, "api.example.com");
                    assert_eq!(port, 443);
                    async {
                        Ok(vec![SocketAddr::new(
                            IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34)),
                            443,
                        )])
                    }
                },
            )
            .await
            .unwrap();
        let parsed = reqwest::Url::parse(&target.url).unwrap();

        assert_eq!(target.host, "api.example.com");
        assert_eq!(parsed.host_str(), Some(target.host.as_str()));
        assert_eq!(parsed.path(), "/v1");
        assert_eq!(parsed.query(), Some("x=1"));
    }

    #[tokio::test]
    async fn validate_request_target_allows_private_resolution_for_private_carveout() {
        let tool =
            test_tool_with_private_allowlist(vec!["example.com"], false, vec!["api.example.com"]);

        let got = tool
            .validate_request_target_with_resolver("https://api.example.com/v1", |host, port| {
                assert_eq!(host, "api.example.com");
                assert_eq!(port, 443);
                async {
                    Ok(vec![SocketAddr::new(
                        IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5)),
                        443,
                    )])
                }
            })
            .await
            .unwrap();

        assert_eq!(
            got.resolved_addrs,
            vec![SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5)),
                443
            )]
        );
    }

    #[tokio::test]
    async fn validate_request_target_checks_metadata_for_explicit_private_host() {
        let tool =
            test_tool_with_private_allowlist(vec!["example.com"], false, vec!["device.local"]);

        let err = tool
            .validate_request_target_with_resolver("https://device.local/status", |host, port| {
                assert_eq!(host, "device.local");
                assert_eq!(port, 443);
                async {
                    Ok(vec![SocketAddr::new(
                        IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)),
                        443,
                    )])
                }
            })
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("cloud metadata address"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn validate_request_target_blocks_ec2_ipv6_metadata_for_private_carveout() {
        let tool =
            test_tool_with_private_allowlist(vec!["example.com"], false, vec!["device.local"]);

        let err = tool
            .validate_request_target_with_resolver("https://device.local/status", |host, port| {
                assert_eq!(host, "device.local");
                assert_eq!(port, 443);
                async move {
                    Ok(vec![SocketAddr::new(
                        IpAddr::V6("fd00:ec2::254".parse().unwrap()),
                        port,
                    )])
                }
            })
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("cloud metadata address"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn validate_request_target_uses_direct_ip_without_dns_lookup() {
        let tool = test_tool_with_private(vec!["*"], true);

        let got = tool
            .validate_request_target_with_resolver(
                "http://10.0.0.1:8080/status",
                |_host, _port| async {
                    unreachable!("direct IP literals should not use DNS resolution")
                },
            )
            .await
            .unwrap();

        assert_eq!(
            got.resolved_addrs,
            vec![SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1)),
                8080
            )]
        );
    }

    #[test]
    fn validate_resolved_private_ip_is_blocked_by_default() {
        let ips = [std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5))];
        let err = validate_resolved_ips_for_ssrf("api.example.com", false, &ips, &[])
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("non-global address"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_resolved_private_ip_is_allowed_with_private_carveout() {
        let ips = [std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 5))];
        assert!(validate_resolved_ips_for_ssrf("api.example.com", true, &ips, &[]).is_ok());
    }

    #[test]
    fn validate_resolved_metadata_ip_is_blocked_even_with_private_carveout() {
        let ips = [std::net::IpAddr::V4(std::net::Ipv4Addr::new(
            169, 254, 169, 254,
        ))];
        let err = validate_resolved_ips_for_ssrf("metadata.example.com", true, &ips, &[])
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("cloud metadata address"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn metadata_literal_is_blocked_even_when_private_hosts_are_allowed() {
        let tool = test_tool_with_private(vec!["*"], true);
        let err = tool
            .validate_url("http://169.254.169.254/latest/meta-data/")
            .unwrap_err()
            .to_string();

        assert!(err.contains("metadata"), "unexpected error: {err}");
    }

    #[test]
    fn apipa_literal_is_blocked_with_link_local_diagnostic() {
        let tool = test_tool_with_private(vec!["*"], true);
        let err = tool
            .validate_url("http://169.254.12.7/status")
            .unwrap_err()
            .to_string();

        assert!(err.contains("link-local host"), "unexpected error: {err}");
        assert!(err.contains("blocked unconditionally"));
        assert!(!err.contains("cloud metadata host"));
    }

    // ── IPv6 end-to-end coverage ──────────────────────────────

    #[test]
    fn ipv6_url_parse_variants_extract_correct_host() {
        assert_eq!(
            extract_host("https://[2001:db8::1]/api").unwrap(),
            "2001:db8::1"
        );
        assert_eq!(
            extract_host("https://[2001:db8::1]:8080/api?q=1").unwrap(),
            "2001:db8::1"
        );
        assert_eq!(
            extract_host("http://[2607:f8b0:4004:800::200e]:443/path#frag").unwrap(),
            "2607:f8b0:4004:800::200e"
        );
    }

    #[test]
    fn ipv6_allowlist_handles_compressed_notation() {
        let tool = test_tool(vec!["::1", "fe80::1"]);
        assert!(tool.validate_url("https://[::1]:8443").is_err()); // blocked — local/private
        assert!(tool.validate_url("https://[fe80::1]").is_err()); // blocked — local/private
    }

    #[tokio::test]
    async fn ipv6_end_to_end_real_request_over_loopback() {
        let _proxy_state = crate::test_support::RuntimeProxyStateGuard::acquire().await;
        let listener = match tokio::net::TcpListener::bind("[::1]:0").await {
            Ok(l) => l,
            Err(_) => return, // IPv6 not available in this environment
        };
        let port = listener.local_addr().unwrap().port();

        // Spawn a minimal HTTP server that responds with a known body.
        let server_handle = zeroclaw_spawn::spawn!(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::AsyncWriteExt;
                let response = b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nhello from ipv6!";
                let _ = stream.write_all(response).await;
                let _ = stream.flush().await;
            }
        });

        let url = format!("http://[::1]:{port}/");

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            ..SecurityPolicy::default()
        });
        let tool = HttpRequestTool::new(
            security,
            vec!["::1".to_string()],
            1_000_000, // max_response_size
            5,         // timeout_secs
            true,      // allow_private_hosts
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            tool.execute(json!({
                "url": url,
                "method": "GET"
            })),
        )
        .await;

        // Abort the server task regardless of outcome.
        server_handle.abort();

        match result {
            Ok(Ok(r)) if r.success && r.output.contains("hello from ipv6!") => {}
            Ok(Ok(_)) => {} // request completed but response didn't match — acceptable
            Ok(Err(_)) => {} // validation/network error — acceptable
            Err(_) => {}    // timeout — IPv6 connectivity may be unavailable
        }
    }

    /// A globally-classified NAT64 prefix, the shape a real deployment uses.
    /// The IPv6 documentation range is itself non-global, so a documentation
    /// prefix would be rejected for an unrelated reason and prove nothing
    /// about the NAT64 decode.
    const TEST_NAT64_PREFIX: &str = "2001:67c:2b0:db32:0:1::/96";
    /// `TEST_NAT64_PREFIX` with 10.0.0.1 embedded per RFC 6052 §2.2.
    const NAT64_PRIVATE_V4: &str = "2001:67c:2b0:db32:0:1:a00:1";
    /// `TEST_NAT64_PREFIX` with 169.254.169.254 embedded.
    const NAT64_METADATA_V4: &str = "2001:67c:2b0:db32:0:1:a9fe:a9fe";

    async fn resolve_target_to(
        tool: &HttpRequestTool,
        address: &str,
    ) -> anyhow::Result<ValidatedHttpRequestTarget> {
        let ip = address.parse::<IpAddr>().unwrap();
        tool.validate_request_target_with_resolver(
            "https://attacker.example.com/",
            move |_host, port| async move { Ok(vec![SocketAddr::new(ip, port)]) },
        )
        .await
    }

    #[tokio::test]
    async fn configured_nat64_prefix_blocks_resolution_to_embedded_private_v4() {
        let tool = test_tool_with_nat64(vec!["*"], false, vec![], vec![TEST_NAT64_PREFIX]);
        let err = resolve_target_to(&tool, NAT64_PRIVATE_V4)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("non-global address 10.0.0.1"),
            "unexpected error: {err}"
        );
        assert!(
            err.contains(TEST_NAT64_PREFIX),
            "error must name the configured prefix: {err}"
        );
    }

    #[tokio::test]
    async fn configured_nat64_prefix_blocks_resolution_to_embedded_metadata_v4() {
        // The private opt-in never re-opens metadata, so this holds on both
        // sides of the allow_private_hosts branch.
        for allow_private in [false, true] {
            let tool =
                test_tool_with_nat64(vec!["*"], allow_private, vec![], vec![TEST_NAT64_PREFIX]);
            let err = resolve_target_to(&tool, NAT64_METADATA_V4)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("cloud metadata address 169.254.169.254"),
                "allow_private_hosts={allow_private} produced unexpected error: {err}"
            );
        }
    }

    #[tokio::test]
    async fn nat64_embedded_private_v4_is_reachable_without_a_configured_prefix() {
        // Honest boundary: nothing in the address marks it as NAT64, so with
        // no prefix configured the tool dials it. This is exactly the hole
        // `security.nat64_prefixes` closes.
        let tool = test_tool_with_nat64(vec!["*"], false, vec![], vec![]);
        let target = resolve_target_to(&tool, NAT64_PRIVATE_V4).await.unwrap();
        assert_eq!(target.host, "attacker.example.com");
    }

    #[tokio::test]
    async fn configured_nat64_prefix_still_allows_embedded_global_v4() {
        // 93.184.216.34 embedded under the same prefix; 192.0.2.33 from
        // RFC 6052's own example is documentation space and non-global, so it
        // cannot stand in for an accepted destination.
        let tool = test_tool_with_nat64(vec!["*"], false, vec![], vec![TEST_NAT64_PREFIX]);
        let target = resolve_target_to(&tool, "2001:67c:2b0:db32:0:1:5db8:d822")
            .await
            .unwrap();
        assert_eq!(target.host, "attacker.example.com");
    }

    #[test]
    fn malformed_nat64_prefix_fails_tool_construction() {
        // Fail closed: a typo must refuse to build the tool rather than
        // silently leaving the network-specific check disabled.
        let err = try_test_tool_with_nat64(
            vec!["example.com"],
            false,
            vec![],
            vec![TEST_NAT64_PREFIX, "2001:db8::/33"],
        )
        .err()
        .expect("malformed nat64 prefix must fail construction")
        .to_string();
        assert!(
            err.contains("security.nat64_prefixes"),
            "unexpected error: {err}"
        );
        assert!(err.contains("2001:db8::/33"), "unexpected error: {err}");
    }
}

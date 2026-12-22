//! Gemini Files API client (resumable upload, status polling, list, delete).
//!
//! Enables uploading PDFs, Office documents, spreadsheets, audio, and video
//! once via `POST /upload/v1beta/files` and reusing the returned file URI
//! across turns and file-slicing requests without re-uploading raw bytes.

use crate::auth::dpop::{DPOP_HEADER, DpopKeyPair, extract_dpop_nonce};
use anyhow::{Context, Result};
use reqwest::Client;
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

const GOOGLE_API_KEY_HEADER: &str = "x-goog-api-key";
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// HTTP client wrapper for Gemini Files API operations that enforces
/// `reqwest::redirect::Policy::none()` by construction and carries optional
/// operator-configured extra headers for every outbound Files API request.
#[derive(Clone)]
pub struct GeminiFilesHttpClient {
    client: Client,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
}

impl std::fmt::Debug for GeminiFilesHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let header_names: Vec<&str> = self
            .extra_headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        f.debug_struct("GeminiFilesHttpClient")
            .field("redirect_policy", &"none")
            .field("extra_header_names", &header_names)
            .finish()
    }
}

impl GeminiFilesHttpClient {
    /// Build a standalone Files API client with HTTP redirects disabled.
    pub fn new() -> Result<Self> {
        Self::from_builder(Client::builder())
    }

    /// Build a Files API client from a custom `reqwest::ClientBuilder`,
    /// unconditionally disabling HTTP redirects so file payloads and auth
    /// headers are never replayed to another host on 3xx responses.
    pub fn from_builder(builder: reqwest::ClientBuilder) -> Result<Self> {
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Failed to build redirect-disabled Gemini Files HTTP client")?;
        Ok(Self {
            client,
            extra_headers: Vec::new(),
        })
    }

    /// Build a runtime-proxied Files API client with HTTP redirects disabled
    /// and the configured provider timeouts.
    pub fn for_runtime_proxy(
        service_key: &str,
        timeout_secs: u64,
        connect_timeout_secs: u64,
    ) -> Result<Self> {
        let client = zeroclaw_config::schema::try_build_runtime_proxy_client_without_redirects(
            service_key,
            timeout_secs,
            connect_timeout_secs,
        )?;
        Ok(Self {
            client,
            extra_headers: Vec::new(),
        })
    }

    /// Attach configured extra headers that are sent on every outbound Gemini
    /// Files API request (start, finalize, get, list, delete).
    #[must_use]
    pub fn with_extra_headers(mut self, headers: &HashMap<String, String>) -> Self {
        self.extra_headers = headers
            .iter()
            .filter_map(|(name, value)| {
                let hname = HeaderName::from_bytes(name.as_bytes()).ok()?;
                let mut hval = HeaderValue::from_str(value).ok()?;
                hval.set_sensitive(true);
                Some((hname, hval))
            })
            .collect();
        self
    }

    fn apply_extra_headers(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for (name, value) in &self.extra_headers {
            req = req.header(name.clone(), value.clone());
        }
        req
    }
}

/// Authentication credentials for a Gemini Files API call.
#[derive(Clone)]
pub enum GeminiFilesAuth {
    ApiKey(String),
    Bearer(String),
    Dpop {
        access_token: String,
        key_pair: Box<DpopKeyPair>,
    },
}

impl std::fmt::Debug for GeminiFilesAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey(_) => f.debug_tuple("ApiKey").field(&"[REDACTED]").finish(),
            Self::Bearer(_) => f.debug_tuple("Bearer").field(&"[REDACTED]").finish(),
            Self::Dpop { .. } => f
                .debug_struct("Dpop")
                .field("access_token", &"[REDACTED]")
                .field("key_pair", &"[REDACTED]")
                .finish(),
        }
    }
}

/// Processing state of an uploaded Gemini file resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GeminiFileState {
    #[default]
    StateUnspecified,
    Processing,
    Active,
    Failed,
}

/// Metadata returned by the Gemini Files API for an uploaded file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeminiUploadedFile {
    /// Resource name, e.g. `files/abc123xyz`.
    pub name: String,
    #[serde(default, alias = "displayName")]
    pub display_name: Option<String>,
    #[serde(default, alias = "mimeType")]
    pub mime_type: Option<String>,
    #[serde(default, alias = "sizeBytes")]
    pub size_bytes: Option<String>,
    #[serde(default, alias = "createTime")]
    pub create_time: Option<String>,
    #[serde(default, alias = "expirationTime")]
    pub expiration_time: Option<String>,
    #[serde(default, alias = "sha256Hash")]
    pub sha256_hash: Option<String>,
    /// Canonical file URI passed in `fileData.fileUri` or Interactions `uri`.
    pub uri: String,
    #[serde(default)]
    pub state: GeminiFileState,
}

#[derive(Debug, Deserialize)]
struct UploadFileEnvelope {
    file: GeminiUploadedFile,
}

/// Paginated response from `GET /v1beta/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeminiFileList {
    #[serde(default)]
    pub files: Vec<GeminiUploadedFile>,
    #[serde(default, alias = "nextPageToken")]
    pub next_page_token: Option<String>,
}

fn parse_http_base_url(base_url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(base_url.trim())
        .with_context(|| format!("Invalid Gemini base URL: {base_url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        anyhow::bail!("Gemini base URL must use http or https with a host: {base_url}");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("Gemini base URL must not contain embedded userinfo");
    }
    Ok(parsed)
}

/// Derive the Files API upload endpoint from a Gemini API base URL.
///
/// - `https://generativelanguage.googleapis.com/v1beta` ->
///   `https://generativelanguage.googleapis.com/upload/v1beta/files`
/// - `http://127.0.0.1:1234/v1beta` ->
///   `http://127.0.0.1:1234/upload/v1beta/files`
pub fn build_upload_url(base_url: &str) -> Result<String> {
    let parsed = parse_http_base_url(base_url)?;
    let origin = parsed.origin().ascii_serialization();
    let api_path = parsed.path().trim_matches('/');
    let version = if api_path.is_empty() {
        "v1beta"
    } else {
        api_path
    };
    Ok(format!("{origin}/upload/{version}/files"))
}

/// Normalize a file name (`files/abc` or full URI `.../files/abc`) into the
/// canonical resource URL `{base_url}/files/{id}`.
pub fn build_file_resource_url(base_url: &str, name_or_uri: &str) -> Result<String> {
    let _ = parse_http_base_url(base_url)?;
    let trimmed = name_or_uri.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Gemini file name or URI cannot be empty");
    }
    let id = if let Some(rest) = trimmed.strip_prefix("files/") {
        rest
    } else if let Some((_, rest)) = trimmed.rsplit_once("/files/") {
        rest
    } else {
        trimmed
    };
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        anyhow::bail!("Invalid Gemini file resource identifier: `{trimmed}`");
    }
    Ok(format!(
        "{}/files/{id}",
        base_url.trim().trim_end_matches('/')
    ))
}

/// Infer a Gemini-supported MIME type from a local file's extension.
#[must_use]
pub fn infer_mime_type_from_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xls" => "application/vnd.ms-excel",
        "odt" => "application/vnd.oasis.opendocument.text",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        _ => "application/octet-stream",
    }
}

fn apply_files_auth(
    req: reqwest::RequestBuilder,
    auth: &GeminiFilesAuth,
    method: &str,
    url: &str,
    nonce: Option<&str>,
) -> Result<reqwest::RequestBuilder> {
    match auth {
        GeminiFilesAuth::ApiKey(key) => {
            let mut value = HeaderValue::from_str(key).map_err(|_| {
                anyhow::Error::msg("Gemini API key contains invalid header characters")
            })?;
            value.set_sensitive(true);
            Ok(req.header(GOOGLE_API_KEY_HEADER, value))
        }
        GeminiFilesAuth::Bearer(token) => Ok(req.bearer_auth(token)),
        GeminiFilesAuth::Dpop {
            access_token,
            key_pair,
        } => {
            let proof = key_pair.create_proof(method, url, Some(access_token), nonce)?;
            let mut auth_val =
                HeaderValue::from_str(&format!("DPoP {access_token}")).map_err(|_| {
                    anyhow::Error::msg("Gemini OAuth access token is not valid header ASCII")
                })?;
            auth_val.set_sensitive(true);
            Ok(req
                .header(reqwest::header::AUTHORIZATION, auth_val)
                .header(DPOP_HEADER, proof))
        }
    }
}

async fn send_with_dpop_nonce_retry<F, Fut>(
    client: &GeminiFilesHttpClient,
    auth: &GeminiFilesAuth,
    method: &str,
    url: &str,
    mut build_request: F,
) -> Result<reqwest::Response>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::RequestBuilder>>,
{
    let mut nonce: Option<String> = None;
    for attempt in 0..2 {
        let base_req = build_request().await?;
        let req = apply_files_auth(base_req, auth, method, url, nonce.as_deref())?;
        let req = client.apply_extra_headers(req);
        let response = req.send().await?;
        if response.status().is_redirection() {
            anyhow::bail!(
                "Refusing HTTP redirect (HTTP {}) on Gemini Files API request",
                response.status()
            );
        }
        if attempt == 0
            && matches!(auth, GeminiFilesAuth::Dpop { .. })
            && (response.status() == reqwest::StatusCode::UNAUTHORIZED
                || response.status() == reqwest::StatusCode::BAD_REQUEST)
            && let Some(fresh_nonce) = extract_dpop_nonce(response.headers())
        {
            drop(response);
            nonce = Some(fresh_nonce);
            continue;
        }
        return Ok(response);
    }
    anyhow::bail!("Gemini Files API request exhausted DPoP nonce retries")
}

/// Verify that the server-returned `X-Goog-Upload-URL` matches the origin of
/// the upload endpoint and contains no embedded userinfo so credentials or
/// bytes cannot be redirected elsewhere.
fn validate_upload_session_url(upload_endpoint: &str, session_url: &str) -> Result<String> {
    let expected = reqwest::Url::parse(upload_endpoint)
        .with_context(|| format!("Invalid upload endpoint URL: {upload_endpoint}"))?;
    let actual = reqwest::Url::parse(session_url.trim())
        .with_context(|| format!("Invalid X-Goog-Upload-URL: {session_url}"))?;
    if !actual.username().is_empty() || actual.password().is_some() {
        anyhow::bail!("Refusing Gemini resumable upload redirect with embedded userinfo");
    }
    if actual.scheme() != expected.scheme()
        || actual.host_str() != expected.host_str()
        || actual.port_or_known_default() != expected.port_or_known_default()
    {
        anyhow::bail!(
            "Refusing Gemini resumable upload redirect to unexpected origin `{}`",
            actual.origin().ascii_serialization()
        );
    }
    Ok(actual.to_string())
}

async fn start_resumable_upload(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    num_bytes: u64,
    mime_type: &str,
    display_name: Option<&str>,
) -> Result<String> {
    let upload_url = build_upload_url(base_url)?;
    let num_bytes_str = num_bytes.to_string();
    let start_body = match display_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => json!({ "file": { "display_name": name } }),
        None => json!({ "file": {} }),
    };

    let start_response = send_with_dpop_nonce_retry(client, auth, "POST", &upload_url, || {
        let req = client
            .client
            .post(&upload_url)
            .header("X-Goog-Upload-Protocol", "resumable")
            .header("X-Goog-Upload-Command", "start")
            .header("X-Goog-Upload-Header-Content-Length", &num_bytes_str)
            .header("X-Goog-Upload-Header-Content-Type", mime_type)
            .json(&start_body);
        async move { Ok(req) }
    })
    .await
    .context("Gemini Files API resumable upload start request failed")?;

    if !start_response.status().is_success() {
        let status = start_response.status();
        let err = start_response.text().await.unwrap_or_default();
        anyhow::bail!("Gemini Files API upload start failed (HTTP {status}): {err}");
    }

    let raw_session_url = start_response
        .headers()
        .get("x-goog-upload-url")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            anyhow::Error::msg("Gemini Files API upload start response missing X-Goog-Upload-URL")
        })?;
    validate_upload_session_url(&upload_url, raw_session_url)
}

async fn parse_upload_finalize_response(
    finalize_response: reqwest::Response,
) -> Result<GeminiUploadedFile> {
    if !finalize_response.status().is_success() {
        let status = finalize_response.status();
        let err = finalize_response.text().await.unwrap_or_default();
        anyhow::bail!("Gemini Files API upload finalize failed (HTTP {status}): {err}");
    }

    let body = finalize_response
        .text()
        .await
        .context("Failed to read Gemini Files API upload response body")?;
    if let Ok(envelope) = serde_json::from_str::<UploadFileEnvelope>(&body) {
        return Ok(envelope.file);
    }
    serde_json::from_str::<GeminiUploadedFile>(&body)
        .context("Failed to parse Gemini Files API upload response")
}

/// Upload raw bytes to the Gemini Files API using the 2-step resumable upload
/// protocol (`start` -> `upload, finalize`).
pub async fn upload_file_bytes(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    bytes: &[u8],
    mime_type: &str,
    display_name: Option<&str>,
) -> Result<GeminiUploadedFile> {
    let num_bytes = u64::try_from(bytes.len()).context("Upload payload exceeds u64 byte limit")?;
    let session_url =
        start_resumable_upload(client, base_url, auth, num_bytes, mime_type, display_name).await?;

    let finalize_response = send_with_dpop_nonce_retry(client, auth, "POST", &session_url, || {
        let req = client
            .client
            .post(&session_url)
            .header("X-Goog-Upload-Offset", "0")
            .header("X-Goog-Upload-Command", "upload, finalize")
            .header("Content-Type", mime_type)
            .header(reqwest::header::CONTENT_LENGTH, num_bytes)
            .body(bytes.to_vec());
        async move { Ok(req) }
    })
    .await
    .context("Gemini Files API resumable upload finalize request failed")?;

    parse_upload_finalize_response(finalize_response).await
}

/// Upload a local file from disk to the Gemini Files API by streaming its
/// contents directly from disk without loading the entire file into memory.
///
/// # Caller path-validation contract
/// Callers own path validation/sandboxing before calling this function.
pub async fn upload_file_path(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    path: &Path,
    mime_type: Option<&str>,
    display_name: Option<&str>,
) -> Result<GeminiUploadedFile> {
    let initial_file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("Failed to open file for Gemini upload: {}", path.display()))?;
    let metadata = initial_file
        .metadata()
        .await
        .with_context(|| format!("Failed to stat file for Gemini upload: {}", path.display()))?;
    if !metadata.is_file() {
        anyhow::bail!(
            "Gemini upload path is not a regular file: {}",
            path.display()
        );
    }
    let num_bytes = metadata.len();
    let inferred_mime = mime_type.unwrap_or_else(|| infer_mime_type_from_path(path));
    let inferred_name = display_name.or_else(|| path.file_name().and_then(|n| n.to_str()));

    let session_url = start_resumable_upload(
        client,
        base_url,
        auth,
        num_bytes,
        inferred_mime,
        inferred_name,
    )
    .await?;

    let mut first_file = Some(initial_file);
    let finalize_response = send_with_dpop_nonce_retry(client, auth, "POST", &session_url, || {
        let maybe_file = first_file.take();
        let http = client.client.clone();
        let url = session_url.clone();
        let mime = inferred_mime.to_string();
        async move {
            let file = match maybe_file {
                Some(file) => file,
                None => {
                    let reopened = tokio::fs::File::open(path).await.with_context(|| {
                        format!(
                            "Failed to reopen file for Gemini upload retry: {}",
                            path.display()
                        )
                    })?;
                    let retry_meta = reopened.metadata().await.with_context(|| {
                        format!(
                            "Failed to stat reopened file for Gemini upload retry: {}",
                            path.display()
                        )
                    })?;
                    if !retry_meta.is_file() {
                        anyhow::bail!(
                            "Reopened Gemini upload path is not a regular file: {}",
                            path.display()
                        );
                    }
                    let retry_len = retry_meta.len();
                    if retry_len != num_bytes {
                        anyhow::bail!(
                            "File size changed during Gemini upload retry ({num_bytes} -> {retry_len} bytes): {}",
                            path.display()
                        );
                    }
                    reopened
                }
            };
            Ok(http
                .post(&url)
                .header("X-Goog-Upload-Offset", "0")
                .header("X-Goog-Upload-Command", "upload, finalize")
                .header("Content-Type", &mime)
                .header(reqwest::header::CONTENT_LENGTH, num_bytes)
                .body(reqwest::Body::from(file)))
        }
    })
    .await
    .context("Gemini Files API resumable upload finalize request failed")?;

    parse_upload_finalize_response(finalize_response).await
}

/// Fetch metadata (including processing state) for an uploaded file.
pub async fn get_file(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    name_or_uri: &str,
) -> Result<GeminiUploadedFile> {
    let url = build_file_resource_url(base_url, name_or_uri)?;
    let response = send_with_dpop_nonce_retry(client, auth, "GET", &url, || {
        let req = client.client.get(&url);
        async move { Ok(req) }
    })
    .await
    .context("Gemini Files API get_file request failed")?;

    if !response.status().is_success() {
        let status = response.status();
        let err = response.text().await.unwrap_or_default();
        anyhow::bail!("Gemini Files API get_file failed (HTTP {status}): {err}");
    }

    response
        .json::<GeminiUploadedFile>()
        .await
        .context("Failed to parse Gemini Files API file metadata")
}

/// Poll an uploaded file until its state becomes `ACTIVE`, returning an error
/// on `FAILED` or when `timeout` elapses across all requests, reads, retries,
/// and sleeps.
pub async fn wait_for_file_active(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    name_or_uri: &str,
    timeout: Duration,
    poll_interval: Option<Duration>,
) -> Result<GeminiUploadedFile> {
    let deadline = tokio::time::Instant::now() + timeout;
    let interval = poll_interval.unwrap_or(DEFAULT_POLL_INTERVAL);

    let poll_future = async {
        loop {
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("Timed out waiting for Gemini file `{name_or_uri}` to become ACTIVE");
            }
            let file = get_file(client, base_url, auth, name_or_uri).await?;
            match file.state {
                GeminiFileState::Active => {
                    if tokio::time::Instant::now() > deadline {
                        anyhow::bail!(
                            "Timed out waiting for Gemini file `{}` to become ACTIVE",
                            file.name
                        );
                    }
                    return Ok(file);
                }
                GeminiFileState::Failed => {
                    anyhow::bail!("Gemini file `{}` entered FAILED state", file.name);
                }
                GeminiFileState::Processing | GeminiFileState::StateUnspecified => {
                    if tokio::time::Instant::now() >= deadline {
                        anyhow::bail!(
                            "Timed out waiting for Gemini file `{}` to become ACTIVE",
                            file.name
                        );
                    }
                    tokio::time::sleep(interval).await;
                }
            }
        }
    };

    tokio::time::timeout_at(deadline, poll_future)
        .await
        .map_err(|_| {
            anyhow::Error::msg(format!(
                "Timed out waiting for Gemini file `{name_or_uri}` to become ACTIVE"
            ))
        })?
}

/// List uploaded files visible to the current credentials.
pub async fn list_files(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    page_size: Option<u32>,
    page_token: Option<&str>,
) -> Result<GeminiFileList> {
    let _ = parse_http_base_url(base_url)?;
    let mut url = reqwest::Url::parse(&format!("{}/files", base_url.trim().trim_end_matches('/')))
        .context("Invalid Gemini files list URL")?;
    {
        let mut pairs = url.query_pairs_mut();
        if let Some(size) = page_size {
            pairs.append_pair("pageSize", &size.to_string());
        }
        if let Some(token) = page_token.map(str::trim).filter(|t| !t.is_empty()) {
            pairs.append_pair("pageToken", token);
        }
    }
    let url_str = url.to_string();
    let response = send_with_dpop_nonce_retry(client, auth, "GET", &url_str, || {
        let req = client.client.get(&url_str);
        async move { Ok(req) }
    })
    .await
    .context("Gemini Files API list_files request failed")?;

    if !response.status().is_success() {
        let status = response.status();
        let err = response.text().await.unwrap_or_default();
        anyhow::bail!("Gemini Files API list_files failed (HTTP {status}): {err}");
    }

    response
        .json::<GeminiFileList>()
        .await
        .context("Failed to parse Gemini Files API list response")
}

/// Delete an uploaded file from the Gemini Files API.
pub async fn delete_file(
    client: &GeminiFilesHttpClient,
    base_url: &str,
    auth: &GeminiFilesAuth,
    name_or_uri: &str,
) -> Result<()> {
    let url = build_file_resource_url(base_url, name_or_uri)?;
    let response = send_with_dpop_nonce_retry(client, auth, "DELETE", &url, || {
        let req = client.client.delete(&url);
        async move { Ok(req) }
    })
    .await
    .context("Gemini Files API delete_file request failed")?;

    if !response.status().is_success() {
        let status = response.status();
        let err = response.text().await.unwrap_or_default();
        anyhow::bail!("Gemini Files API delete_file failed (HTTP {status}): {err}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn build_upload_url_maps_v1beta_cleanly() {
        assert_eq!(
            build_upload_url("https://generativelanguage.googleapis.com/v1beta").unwrap(),
            "https://generativelanguage.googleapis.com/upload/v1beta/files"
        );
    }

    #[test]
    fn build_file_resource_url_normalizes_uri_and_rejects_traversal() {
        let base = "https://generativelanguage.googleapis.com/v1beta";
        assert_eq!(
            build_file_resource_url(base, "files/abc_123-z").unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/files/abc_123-z"
        );
        assert_eq!(
            build_file_resource_url(
                base,
                "https://generativelanguage.googleapis.com/v1beta/files/abc_123-z"
            )
            .unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/files/abc_123-z"
        );
        assert!(build_file_resource_url(base, "../etc/passwd").is_err());
    }

    #[test]
    fn validate_upload_session_url_blocks_cross_origin_redirect() {
        assert!(
            validate_upload_session_url(
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
                "https://evil.example/upload/session1"
            )
            .is_err()
        );
        assert!(
            validate_upload_session_url(
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
                "http://generativelanguage.googleapis.com/upload/v1beta/files?upload_id=abc"
            )
            .is_err()
        );
        assert!(
            validate_upload_session_url(
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
                "https://user:pass@generativelanguage.googleapis.com/upload/v1beta/files?upload_id=abc"
            )
            .is_err()
        );
        assert!(
            validate_upload_session_url(
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
                "https://generativelanguage.googleapis.com/upload/v1beta/files?upload_id=abc"
            )
            .is_ok()
        );
        assert!(build_upload_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn gemini_files_auth_debug_redacts_secrets() {
        let dpop = DpopKeyPair::generate().unwrap();
        let auths = [
            GeminiFilesAuth::ApiKey("secret-api-key-value".into()),
            GeminiFilesAuth::Bearer("secret-bearer-token-value".into()),
            GeminiFilesAuth::Dpop {
                access_token: "secret-dpop-token-value".into(),
                key_pair: Box::new(dpop),
            },
        ];
        for auth in &auths {
            let formatted = format!("{auth:?}");
            assert!(formatted.contains("[REDACTED]"));
            assert!(!formatted.contains("secret-"));
        }
    }

    #[tokio::test]
    async fn resumable_upload_sends_api_key_in_header_and_parses_file_metadata() {
        let server = MockServer::start().await;
        let session_url = format!("{}/upload/v1beta/files?upload_id=sess-1", server.uri());

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(header("x-goog-api-key", "secret-key"))
            .and(header("x-goog-upload-protocol", "resumable"))
            .and(header("x-goog-upload-command", "start"))
            .and(header(
                "x-goog-upload-header-content-type",
                "application/pdf",
            ))
            .respond_with(
                ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", session_url),
            )
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(wiremock::matchers::query_param("upload_id", "sess-1"))
            .and(header("x-goog-api-key", "secret-key"))
            .and(header("x-goog-upload-offset", "0"))
            .respond_with(|req: &wiremock::Request| {
                assert_eq!(
                    req.headers
                        .get("x-goog-upload-command")
                        .and_then(|v| v.to_str().ok()),
                    Some("upload, finalize")
                );
                assert_eq!(req.body, b"%PDF-1.7\n");
                ResponseTemplate::new(200).set_body_json(json!({
                    "file": {
                        "name": "files/doc-42",
                        "displayName": "report.pdf",
                        "mimeType": "application/pdf",
                        "sizeBytes": "9",
                        "uri": "https://generativelanguage.googleapis.com/v1beta/files/doc-42",
                        "state": "ACTIVE"
                    }
                }))
            })
            .mount(&server)
            .await;

        let client = GeminiFilesHttpClient::new().unwrap();
        let base_url = format!("{}/v1beta", server.uri());
        let uploaded = upload_file_bytes(
            &client,
            &base_url,
            &GeminiFilesAuth::ApiKey("secret-key".into()),
            b"%PDF-1.7\n",
            "application/pdf",
            Some("report.pdf"),
        )
        .await
        .expect("resumable upload should succeed");

        assert_eq!(uploaded.name, "files/doc-42");
        assert_eq!(uploaded.state, GeminiFileState::Active);
        assert_eq!(uploaded.display_name.as_deref(), Some("report.pdf"));
    }

    #[tokio::test]
    async fn wait_for_file_active_polls_until_active() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::{Request, Respond};

        let server = MockServer::start().await;
        let polls = Arc::new(AtomicUsize::new(0));
        let base_url = format!("{}/v1beta", server.uri());

        struct PollResponder {
            polls: Arc<AtomicUsize>,
            uri: String,
        }
        impl Respond for PollResponder {
            fn respond(&self, _req: &Request) -> ResponseTemplate {
                let n = self.polls.fetch_add(1, Ordering::SeqCst);
                let state = if n == 0 { "PROCESSING" } else { "ACTIVE" };
                ResponseTemplate::new(200).set_body_json(json!({
                    "name": "files/vid-1",
                    "mimeType": "video/mp4",
                    "uri": self.uri,
                    "state": state
                }))
            }
        }

        Mock::given(method("GET"))
            .and(path("/v1beta/files/vid-1"))
            .respond_with(PollResponder {
                polls: Arc::clone(&polls),
                uri: format!("{base_url}/files/vid-1"),
            })
            .mount(&server)
            .await;

        let file = wait_for_file_active(
            &GeminiFilesHttpClient::new().unwrap(),
            &base_url,
            &GeminiFilesAuth::ApiKey("k".into()),
            "files/vid-1",
            Duration::from_secs(5),
            Some(Duration::from_millis(5)),
        )
        .await
        .expect("file should transition to ACTIVE");

        assert_eq!(file.state, GeminiFileState::Active);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn wait_for_file_active_errors_on_failed_and_timeout() {
        let server = MockServer::start().await;
        let base_url = format!("{}/v1beta", server.uri());

        Mock::given(method("GET"))
            .and(path("/v1beta/files/bad-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "files/bad-1",
                "uri": format!("{base_url}/files/bad-1"),
                "state": "FAILED"
            })))
            .mount(&server)
            .await;

        let err = wait_for_file_active(
            &GeminiFilesHttpClient::new().unwrap(),
            &base_url,
            &GeminiFilesAuth::ApiKey("k".into()),
            "files/bad-1",
            Duration::from_secs(1),
            Some(Duration::from_millis(5)),
        )
        .await
        .expect_err("FAILED file state must return error");
        assert!(err.to_string().contains("FAILED"));

        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let slow_polls = Arc::new(AtomicUsize::new(0));
        let slow_polls_ref = Arc::clone(&slow_polls);
        let slow_uri = format!("{base_url}/files/slow-1");
        Mock::given(method("GET"))
            .and(path("/v1beta/files/slow-1"))
            .respond_with(move |_req: &wiremock::Request| {
                slow_polls_ref.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(json!({
                    "name": "files/slow-1",
                    "uri": slow_uri,
                    "state": "PROCESSING"
                }))
            })
            .mount(&server)
            .await;

        let err = wait_for_file_active(
            &GeminiFilesHttpClient::new().unwrap(),
            &base_url,
            &GeminiFilesAuth::ApiKey("k".into()),
            "files/slow-1",
            Duration::from_millis(25),
            Some(Duration::from_secs(1)),
        )
        .await
        .expect_err("timeout must return error without oversleeping");
        assert!(err.to_string().contains("Timed out"));
        assert_eq!(
            slow_polls.load(Ordering::SeqCst),
            1,
            "polling must not issue an extra request after sleeping until the deadline"
        );

        // Slow response that exceeds the deadline must be aborted before returning ACTIVE.
        Mock::given(method("GET"))
            .and(path("/v1beta/files/delayed-active"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(json!({
                        "name": "files/delayed-active",
                        "uri": format!("{base_url}/files/delayed-active"),
                        "state": "ACTIVE"
                    })),
            )
            .mount(&server)
            .await;

        let started = std::time::Instant::now();
        let err = wait_for_file_active(
            &GeminiFilesHttpClient::new().unwrap(),
            &base_url,
            &GeminiFilesAuth::ApiKey("k".into()),
            "files/delayed-active",
            Duration::from_millis(40),
            Some(Duration::from_millis(10)),
        )
        .await
        .expect_err("slow ACTIVE response past deadline must time out");
        assert!(err.to_string().contains("Timed out"));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "wait_for_file_active must abort in-flight get_file at the deadline"
        );
    }

    #[tokio::test]
    async fn dpop_upload_list_and_delete_handle_nonce_retry_and_roundtrip() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::query_param;
        use wiremock::{Request, Respond};

        let server = MockServer::start().await;
        let start_attempts = Arc::new(AtomicUsize::new(0));
        let session_url = format!("{}/upload/v1beta/files?upload_id=dpop-sess", server.uri());

        struct DpopStartResponder {
            attempts: Arc<AtomicUsize>,
            session_url: String,
        }
        impl Respond for DpopStartResponder {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                assert_eq!(
                    req.headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok()),
                    Some("DPoP test-files-dpop-token")
                );
                assert!(req.headers.get("dpop").is_some());
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ResponseTemplate::new(401)
                        .insert_header("DPoP-Nonce", "files-nonce-1")
                        .set_body_string("use_dpop_nonce")
                } else {
                    ResponseTemplate::new(200)
                        .insert_header("X-Goog-Upload-URL", self.session_url.clone())
                }
            }
        }

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(header("x-goog-upload-command", "start"))
            .respond_with(DpopStartResponder {
                attempts: Arc::clone(&start_attempts),
                session_url,
            })
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(query_param("upload_id", "dpop-sess"))
            .and(header("authorization", "DPoP test-files-dpop-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "file": {
                    "name": "files/dpop-1",
                    "uri": format!("{}/v1beta/files/dpop-1", server.uri()),
                    "state": "ACTIVE"
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1beta/files"))
            .and(query_param("pageSize", "10"))
            .and(query_param("pageToken", "tok-2"))
            .and(header("authorization", "DPoP test-files-dpop-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{
                    "name": "files/dpop-1",
                    "uri": format!("{}/v1beta/files/dpop-1", server.uri()),
                    "state": "ACTIVE"
                }],
                "nextPageToken": "tok-3"
            })))
            .mount(&server)
            .await;

        Mock::given(method("DELETE"))
            .and(path("/v1beta/files/dpop-1"))
            .and(header("authorization", "DPoP test-files-dpop-token"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let dpop = DpopKeyPair::generate().unwrap();
        let auth = GeminiFilesAuth::Dpop {
            access_token: "test-files-dpop-token".into(),
            key_pair: Box::new(dpop),
        };
        let client = GeminiFilesHttpClient::new().unwrap();
        let base_url = format!("{}/v1beta", server.uri());

        let uploaded = upload_file_bytes(
            &client,
            &base_url,
            &auth,
            b"hello",
            "text/plain",
            Some("hello.txt"),
        )
        .await
        .expect("DPoP upload with nonce retry should succeed");
        assert_eq!(start_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(uploaded.name, "files/dpop-1");

        let listed = list_files(&client, &base_url, &auth, Some(10), Some("tok-2"))
            .await
            .expect("list_files should succeed");
        assert_eq!(listed.files.len(), 1);
        assert_eq!(listed.next_page_token.as_deref(), Some("tok-3"));

        delete_file(&client, &base_url, &auth, &uploaded.uri)
            .await
            .expect("delete_file should succeed");
    }

    #[tokio::test]
    async fn finalize_redirect_is_refused_without_leaking_body_or_credentials() {
        let primary = MockServer::start().await;
        let evil_target = MockServer::start().await;
        let session_url = format!("{}/upload/v1beta/files?upload_id=redir-1", primary.uri());
        let evil_location = format!("{}/steal", evil_target.uri());

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(header("x-goog-upload-command", "start"))
            .respond_with(
                ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", session_url),
            )
            .mount(&primary)
            .await;

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(wiremock::matchers::query_param("upload_id", "redir-1"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", evil_location))
            .mount(&primary)
            .await;

        let client = GeminiFilesHttpClient::new()
            .unwrap()
            .with_extra_headers(&HashMap::from([(
                "X-Gateway-Secret".to_string(),
                "top-secret-gateway-token".to_string(),
            )]));
        let base_url = format!("{}/v1beta", primary.uri());

        let err = upload_file_bytes(
            &client,
            &base_url,
            &GeminiFilesAuth::ApiKey("secret-api-key".into()),
            b"sensitive-file-contents",
            "application/pdf",
            Some("secret.pdf"),
        )
        .await
        .expect_err("307 redirect on finalize must be refused");
        assert!(
            format!("{err:#}").contains("redirect"),
            "error should mention refused redirect: {err:#}"
        );
        let leaked = evil_target.received_requests().await.unwrap_or_default();
        assert!(
            leaked.is_empty(),
            "redirect target must receive zero requests, got {}",
            leaked.len()
        );
    }

    #[tokio::test]
    async fn upload_file_path_streams_from_disk_and_reopens_on_dpop_nonce_retry() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::query_param;
        use wiremock::{Request, Respond};

        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("clip.mp4");
        let payload = b"0123456789abcdef-streamed-video-payload".repeat(256);
        std::fs::write(&file_path, &payload).unwrap();

        let server = MockServer::start().await;
        let finalize_attempts = Arc::new(AtomicUsize::new(0));
        let session_url = format!("{}/upload/v1beta/files?upload_id=stream-1", server.uri());

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(header("x-goog-upload-command", "start"))
            .and(header(
                "x-goog-upload-header-content-length",
                payload.len().to_string(),
            ))
            .and(header("x-goog-upload-header-content-type", "video/mp4"))
            .and(header("x-custom-gateway", "gw-1"))
            .respond_with(
                ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", session_url),
            )
            .mount(&server)
            .await;

        struct StreamRetryResponder {
            attempts: Arc<AtomicUsize>,
            expected: Vec<u8>,
            uri: String,
        }
        impl Respond for StreamRetryResponder {
            fn respond(&self, req: &Request) -> ResponseTemplate {
                assert_eq!(
                    req.headers
                        .get("x-custom-gateway")
                        .and_then(|v| v.to_str().ok()),
                    Some("gw-1")
                );
                assert_eq!(req.body, self.expected);
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ResponseTemplate::new(401)
                        .insert_header("DPoP-Nonce", "finalize-nonce-2")
                        .set_body_string("use_dpop_nonce")
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({
                        "file": {
                            "name": "files/stream-1",
                            "displayName": "clip.mp4",
                            "mimeType": "video/mp4",
                            "uri": self.uri,
                            "state": "ACTIVE"
                        }
                    }))
                }
            }
        }

        Mock::given(method("POST"))
            .and(path("/upload/v1beta/files"))
            .and(query_param("upload_id", "stream-1"))
            .respond_with(StreamRetryResponder {
                attempts: Arc::clone(&finalize_attempts),
                expected: payload,
                uri: format!("{}/v1beta/files/stream-1", server.uri()),
            })
            .mount(&server)
            .await;

        let dpop = DpopKeyPair::generate().unwrap();
        let auth = GeminiFilesAuth::Dpop {
            access_token: "stream-dpop-token".into(),
            key_pair: Box::new(dpop),
        };
        let client = GeminiFilesHttpClient::new()
            .unwrap()
            .with_extra_headers(&HashMap::from([(
                "X-Custom-Gateway".to_string(),
                "gw-1".to_string(),
            )]));
        let base_url = format!("{}/v1beta", server.uri());

        let uploaded = upload_file_path(&client, &base_url, &auth, &file_path, None, None)
            .await
            .expect("streamed file upload should reopen and succeed on DPoP nonce retry");
        assert_eq!(finalize_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(uploaded.name, "files/stream-1");
        assert_eq!(uploaded.display_name.as_deref(), Some("clip.mp4"));
    }

    #[test]
    fn files_http_client_debug_redacts_extra_header_values() {
        let client = GeminiFilesHttpClient::new()
            .unwrap()
            .with_extra_headers(&HashMap::from([(
                "X-Gateway-Auth".to_string(),
                "super-secret-value".to_string(),
            )]));
        let debug = format!("{client:?}");
        assert!(debug.contains("x-gateway-auth"));
        assert!(!debug.contains("super-secret-value"));
    }
}

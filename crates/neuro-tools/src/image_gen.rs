use crate::helpers::{domain_guard, response_body};
use anyhow::Context;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use neuro_api::media::{MarkerKind, RenderedMarker};
use neuro_api::tool::{Tool, ToolOutput, ToolResult, with_ephemeral_workspace_warning};
use neuro_config::policy::SecurityPolicy;
use neuro_config::policy::ToolOperation;
use neuro_config::providers::ModelProviders;
use neuro_config::schema::ImageGenConfig;
use reqwest::header::LOCATION;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

const FAL_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
const FAL_ERROR_LIMIT_BYTES: usize = 16 * 1024;
const GENERATED_IMAGE_LIMIT_BYTES: usize = 20 * 1024 * 1024;
const MAX_IMAGE_REDIRECTS: usize = 10;

struct ValidatedImageTarget {
    url: reqwest::Url,
    host: String,
    resolved_addrs: Vec<SocketAddr>,
}

fn parse_public_https_url(raw_url: &str) -> anyhow::Result<(reqwest::Url, String, u16)> {
    let raw_url = raw_url.trim();
    if raw_url.is_empty() || raw_url.chars().any(char::is_whitespace) {
        anyhow::bail!("Generated image URL must be a non-empty URL without whitespace");
    }

    let mut url = reqwest::Url::parse(raw_url).context("Invalid generated image URL")?;
    if url.scheme() != "https" {
        anyhow::bail!("Generated image URL must use HTTPS");
    }
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("Generated image URL userinfo is not allowed");
    }

    let request_host = url
        .host_str()
        .ok_or_else(|| anyhow::Error::msg("Generated image URL must include a host"))?;
    if request_host.ends_with('.') {
        anyhow::bail!("Generated image URL host must not end with a dot");
    }
    let host = domain_guard::normalize_domain(request_host)
        .ok_or_else(|| anyhow::Error::msg("Generated image URL host is invalid"))?;
    let ip_literal = host.parse::<IpAddr>().ok();
    if domain_guard::is_private_or_local_host(&host) {
        anyhow::bail!("Generated image URL targets a local or non-global host");
    }
    if ip_literal.is_some_and(domain_guard::is_cloud_metadata_ip) {
        anyhow::bail!("Generated image URL targets a cloud metadata host");
    }

    // Request the host that was validated, not the raw spelling. Normalization
    // can change the host (a leading dot is stripped), and the DNS pin applied
    // by `generated_image_client_with_builder` is keyed on the normalized host.
    // Without this, `resolve_to_addrs` never matches the request host and
    // reqwest silently falls back to its own unvalidated lookup. IP-literal
    // hosts are left alone: they carry no DNS pin, and `set_host` rejects the
    // unbracketed IPv6 form that normalization produces.
    if ip_literal.is_none() {
        url.set_host(Some(&host))
            .map_err(|_| anyhow::Error::msg("Generated image URL host is invalid"))?;
    }

    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::Error::msg("Generated image URL must include a valid port"))?;
    Ok((url, host, port))
}

async fn validate_image_target(
    raw_url: &str,
    nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<ValidatedImageTarget> {
    let (url, host, port) = parse_public_https_url(raw_url)?;
    let resolved_addrs = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        tokio::net::lookup_host((host.as_str(), port))
            .await
            .with_context(|| format!("Failed to resolve generated image host '{host}'"))?
            .collect::<Vec<_>>()
    };
    let ips = resolved_addrs
        .iter()
        .map(|addr| addr.ip())
        .collect::<Vec<_>>();
    domain_guard::validate_resolved_ips_are_public(&host, &ips, nat64_prefixes)?;

    Ok(ValidatedImageTarget {
        url,
        host,
        resolved_addrs,
    })
}

fn generated_image_client_with_builder(
    target: &ValidatedImageTarget,
    builder: reqwest::ClientBuilder,
) -> anyhow::Result<reqwest::Client> {
    let builder = builder
        .timeout(std::time::Duration::from_secs(120))
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    let builder = if target.host.parse::<IpAddr>().is_ok() {
        builder
    } else {
        builder.resolve_to_addrs(&target.host, &target.resolved_addrs)
    };
    builder
        .build()
        .context("Failed to build generated image HTTP client")
}

fn generated_image_client(target: &ValidatedImageTarget) -> anyhow::Result<reqwest::Client> {
    generated_image_client_with_builder(target, reqwest::Client::builder())
}

async fn prepare_generated_image_target(
    raw_url: &str,
    nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<(ValidatedImageTarget, reqwest::Client)> {
    let target = validate_image_target(raw_url, nat64_prefixes).await?;
    let client = generated_image_client(&target)?;
    Ok((target, client))
}

fn resolve_redirect_url(current: &reqwest::Url, location: &str) -> anyhow::Result<reqwest::Url> {
    current
        .join(location)
        .context("Invalid generated image redirect target")
}

/// Resolve the output filename stem (no extension) for a generated image.
///
/// A caller-supplied `filename` is used verbatim with path components stripped
/// (traversal-safe). When none is given, a unique timestamped default
/// (`generated_image_<nanos>`) is returned so successive default generations
/// never clobber each other. `nanos` is injected so the selection is testable.
fn resolve_image_filename(filename_arg: Option<&str>, nanos: u128) -> String {
    filename_arg
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            PathBuf::from(s).file_name().map_or_else(
                || "generated_image".to_string(),
                |n| n.to_string_lossy().to_string(),
            )
        })
        .unwrap_or_else(|| format!("generated_image_{nanos}"))
}

/// Format the tool output for a saved image.
///
/// Emits the saved path in BOTH a durable `File:` line (survives marker
/// stripping in older turns) and an explicit `[IMAGE:<path>]` marker the
/// multimodal pipeline inlines. Both carry the same path so the runtime
/// canonicalizer dedups them.
fn format_image_tool_output(
    path_display: &str,
    size_kb: usize,
    model: &str,
    prompt: &str,
) -> String {
    format!(
        "Image generated successfully.\n\
         File: {path_display}\n\
         Size: {size_kb} KB\n\
         Model: {model}\n\
         Prompt: {prompt}",
    )
}

async fn read_fal_success_body(response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let body = response_body::read_bounded(response, Some(FAL_RESPONSE_LIMIT_BYTES))
        .await
        .context("Failed to read fal.ai response")?;
    if body.overflowed {
        anyhow::bail!("fal.ai response exceeds the 1 MiB size limit");
    }
    Ok(body.bytes)
}

async fn read_fal_error_text(response: reqwest::Response) -> anyhow::Result<String> {
    response_body::read_text(response, Some(FAL_ERROR_LIMIT_BYTES))
        .await
        .map(|(text, _)| text)
}

async fn read_generated_image_body(response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let body = response_body::read_bounded(response, Some(GENERATED_IMAGE_LIMIT_BYTES))
        .await
        .context("Failed to read generated image bytes")?;
    if body.overflowed {
        anyhow::bail!(
            "Generated image exceeds the {} MiB size limit",
            GENERATED_IMAGE_LIMIT_BYTES / (1024 * 1024)
        );
    }
    Ok(body.bytes)
}

/// Image generation backend credentials.
#[derive(Clone, Debug)]
enum ImageGenCredentials {
    /// Legacy fal.ai synchronous API (`https://fal.run/{model}`).
    Fal { api_key_env: String },
    /// OpenAI-compatible `POST {base}/images/generations` (DALL-E shape).
    OpenAiCompatible {
        api_base_url: String,
        api_key: String,
    },
}

/// HTTP timeout for image generation backends (nanobanana and similar can exceed 120s).
const IMAGE_GEN_HTTP_TIMEOUT_SECS: u64 = 300;

///
/// When `[image_gen].model_provider` is set, uses the provider's URI and API
/// key with the OpenAI-compatible images API. Otherwise falls back to fal.ai
/// with `api_key_env`.
pub struct ImageGenTool {
    security: Arc<SecurityPolicy>,
    workspace_dir: PathBuf,
    default_model: String,
    default_size: String,
    credentials: ImageGenCredentials,
    /// Whether the saved image persists on the host filesystem. `false` on an
    /// ephemeral runtime (Docker tmpfs / no volume mount), where the PNG is
    /// written inside the container but invisible on the host and discarded at
    /// session end. When `false`, a successful generation carries a loud
    /// ephemeral-workspace warning. Mirrors
    /// [`super::file_write::FileWriteTool`]. See issue #4627.
    persistent_writes: bool,
    nat64_prefixes: Vec<domain_guard::Nat64Prefix>,
}

impl ImageGenTool {
    pub fn new(
        security: Arc<SecurityPolicy>,
        workspace_dir: PathBuf,
        default_model: String,
        api_key_env: String,
        nat64_prefixes: Vec<String>,
    ) -> anyhow::Result<Self> {
        Self::new_with_persistence(
            security,
            workspace_dir,
            default_model,
            api_key_env,
            true,
            nat64_prefixes,
        )
    }

    /// Construct with an explicit persistence flag derived from the active
    /// runtime adapter's `has_filesystem_access()`. Mirrors
    /// [`super::file_write::FileWriteTool::new_with_persistence`].
    pub fn new_with_persistence(
        security: Arc<SecurityPolicy>,
        workspace_dir: PathBuf,
        default_model: String,
        api_key_env: String,
        persistent_writes: bool,
        nat64_prefixes: Vec<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            security,
            workspace_dir,
            default_model,
            default_size: "1024x1024".into(),
            credentials: ImageGenCredentials::Fal { api_key_env },
            persistent_writes,
            nat64_prefixes: domain_guard::parse_nat64_prefixes(
                &nat64_prefixes,
                "security.nat64_prefixes",
            )?,
        })
    }

    /// Build from `[image_gen]` config, resolving provider credentials when set.
    pub fn from_config(
        security: Arc<SecurityPolicy>,
        workspace_dir: PathBuf,
        config: &ImageGenConfig,
        providers: &ModelProviders,
        persistent_writes: bool,
        nat64_prefixes: Vec<String>,
    ) -> Result<Self, String> {
        let credentials = if !config.model_provider.is_empty() {
            let (api_base_url, api_key) =
                resolve_openai_provider(&config.model_provider, providers)?;
            ImageGenCredentials::OpenAiCompatible {
                api_base_url,
                api_key,
            }
        } else {
            ImageGenCredentials::Fal {
                api_key_env: config.api_key_env.clone(),
            }
        };

        Ok(Self {
            security,
            workspace_dir,
            default_model: config.default_model.clone(),
            default_size: config.default_size.clone(),
            credentials,
            persistent_writes,
            nat64_prefixes: domain_guard::parse_nat64_prefixes(
                &nat64_prefixes,
                "security.nat64_prefixes",
            )
            .map_err(|e| e.to_string())?,
        })
    }

    /// Build a reusable HTTP client with reasonable timeouts.
    fn http_client() -> anyhow::Result<reqwest::Client> {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(IMAGE_GEN_HTTP_TIMEOUT_SECS))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Failed to build fal.ai HTTP client")
    }

    async fn download_generated_image(
        image_url: &str,
        nat64_prefixes: &[domain_guard::Nat64Prefix],
    ) -> anyhow::Result<Vec<u8>> {
        let mut current_url =
            reqwest::Url::parse(image_url).context("Invalid generated image URL")?;

        for redirect_count in 0..=MAX_IMAGE_REDIRECTS {
            let (target, client) =
                prepare_generated_image_target(current_url.as_str(), nat64_prefixes).await?;
            let response = client
                .get(target.url.clone())
                .send()
                .await
                .context("Failed to download generated image")?;

            if response.status().is_redirection() {
                if redirect_count == MAX_IMAGE_REDIRECTS {
                    anyhow::bail!("Too many generated image redirects (max {MAX_IMAGE_REDIRECTS})");
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .ok_or_else(|| anyhow::Error::msg("Generated image redirect omitted Location"))?
                    .to_str()
                    .context("Generated image redirect Location is not valid text")?;
                current_url = resolve_redirect_url(&target.url, location)?;
                continue;
            }

            if !response.status().is_success() {
                anyhow::bail!(
                    "Generated image download failed with HTTP {}",
                    response.status()
                );
            }

            return read_generated_image_body(response).await;
        }

        anyhow::bail!("Generated image redirect limit exceeded")
    }

    /// Read an API key from the environment.
    fn read_api_key(env_var: &str) -> Result<String, String> {
        std::env::var(env_var)
            .map(|v| v.trim().to_string())
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("Missing API key: set the {env_var} environment variable"))
    }

    /// Core generation logic: call the configured backend, download/decode image, save.
    async fn generate(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        let prompt = match args.get("prompt").and_then(|v| v.as_str()) {
            Some(p) if !p.trim().is_empty() => p.trim().to_string(),
            _ => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some("Missing required parameter: 'prompt'".into()),
                });
            }
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let safe_name =
            resolve_image_filename(args.get("filename").and_then(|v| v.as_str()), nanos);

        match &self.credentials {
            ImageGenCredentials::OpenAiCompatible {
                api_base_url,
                api_key,
            } => {
                let model = self.default_model.as_str();
                let size = args
                    .get("size")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&self.default_size);
                if let Err(msg) = validate_openai_model(model) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(msg),
                    });
                }
                if let Err(msg) = validate_openai_size(size) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(msg),
                    });
                }
                self.generate_openai_compatible(
                    api_base_url,
                    api_key,
                    model,
                    &prompt,
                    size,
                    &safe_name,
                )
                .await
            }
            ImageGenCredentials::Fal { api_key_env } => {
                let model = args
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&self.default_model);
                let size = args
                    .get("size")
                    .and_then(|v| v.as_str())
                    .unwrap_or("square_hd");
                if let Err(msg) = validate_fal_size(size) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(msg),
                    });
                }
                if let Err(msg) = validate_fal_model(model) {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(msg),
                    });
                }
                let api_key = match Self::read_api_key(api_key_env) {
                    Ok(k) => k,
                    Err(msg) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(msg),
                        });
                    }
                };
                self.generate_fal(api_key, model, &prompt, size, &safe_name)
                    .await
            }
        }
    }

    async fn generate_openai_compatible(
        &self,
        api_base_url: &str,
        api_key: &str,
        model: &str,
        prompt: &str,
        size: &str,
        safe_name: &str,
    ) -> anyhow::Result<ToolResult> {
        let client = Self::http_client()?;
        let url = openai_images_generations_url(api_base_url);

        let body = json!({
            "model": model,
            "prompt": prompt,
            "n": 1,
            "size": size,
        });

        let resp = client
            .post(&url)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("image generation request failed ({url})"))?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "image generation API error ({status}): {body_text}"
                )),
            });
        }

        let resp_json: serde_json::Value = resp
            .json()
            .await
            .context("Failed to parse image generation response as JSON")?;

        let bytes = match decode_openai_image_bytes(&resp_json, &self.nat64_prefixes).await {
            Ok(b) => b,
            Err(err) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(err.to_string()),
                });
            }
        };

        self.save_image_bytes(&bytes, safe_name, model, prompt)
            .await
    }

    async fn generate_fal(
        &self,
        api_key: String,
        model: &str,
        prompt: &str,
        size: &str,
        safe_name: &str,
    ) -> anyhow::Result<ToolResult> {
        // ── Call fal.ai ────────────────────────────────────────────
        let client = Self::http_client()?;
        let url = format!("https://fal.run/{model}");

        let body = json!({
            "prompt": prompt,
            "image_size": size,
            "num_images": 1
        });

        let resp = client
            .post(&url)
            .header("Authorization", format!("Key {api_key}"))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .context("fal.ai request failed")?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = read_fal_error_text(resp).await.unwrap_or_default();
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("fal.ai API error ({status}): {body_text}")),
            });
        }

        let fal_body = read_fal_success_body(resp).await?;
        let resp_json: serde_json::Value =
            serde_json::from_slice(&fal_body).context("Failed to parse fal.ai response as JSON")?;

        let image_url = resp_json
            .pointer("/images/0/url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ::neuro_log::record!(
                    ERROR,
                    ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Fail)
                        .with_outcome(::neuro_log::EventOutcome::Failure),
                    "image_gen: fal.ai response missing image URL"
                );
                anyhow::Error::msg("No image URL in fal.ai response")
            })?;

        // ── Download image ─────────────────────────────────────────
        let bytes = match Self::download_generated_image(image_url, &self.nat64_prefixes).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(error.to_string()),
                });
            }
        };

        self.save_image_bytes(&bytes, safe_name, model, prompt)
            .await
    }

    async fn save_image_bytes(
        &self,
        bytes: &[u8],
        safe_name: &str,
        model: &str,
        prompt: &str,
    ) -> anyhow::Result<ToolResult> {
        let images_dir = self.workspace_dir.join("images");
        tokio::fs::create_dir_all(&images_dir)
            .await
            .context("Failed to create images directory")?;

        let output_path = images_dir.join(format!("{safe_name}.png"));
        tokio::fs::write(&output_path, bytes)
            .await
            .context("Failed to write image file")?;

        let size_kb = bytes.len() / 1024;
        let path_display = output_path.display().to_string();
        let output = format_image_tool_output(&path_display, size_kb, model, prompt);

        // The generated image is declared as an attachment; the body keeps
        // the durable File: line instead of marker syntax (which is text
        // under the attachment-identity contract and would never promote).
        Ok(ToolResult {
            success: true,
            output: output.into(),
            error: None,
        }
        .with_attachment(RenderedMarker {
            target: path_display,
            kind: MarkerKind::Image,
        }))
    }
}

/// Generate an avatar image and return square JPEG bytes (in memory, no
/// filesystem write) using the OpenAI-compatible backend configured in
/// `[image_gen]`.
///
/// Telegram's `setMyProfilePhoto type=static` requires a JPEG, so the decoded
/// image (typically PNG) is center-cropped to a square and re-encoded as JPEG.
/// Returns an error when `[image_gen]` has no OpenAI-compatible
/// `model_provider` (e.g. fal.ai-only), so the caller can prompt the operator
/// to enable it.
pub async fn generate_avatar_jpeg(
    config: &ImageGenConfig,
    providers: &ModelProviders,
    prompt: &str,
) -> anyhow::Result<Vec<u8>> {
    if config.model_provider.trim().is_empty() {
        anyhow::bail!(
            "image_gen: avatar generation needs an OpenAI-compatible [image_gen].model_provider"
        );
    }
    let (api_base_url, api_key) =
        resolve_openai_provider(&config.model_provider, providers).map_err(anyhow::Error::msg)?;
    let model = config.default_model.clone();
    let size = square_size(&config.default_size);

    let client = ImageGenTool::http_client()?;
    let url = openai_images_generations_url(&api_base_url);
    let body = json!({ "model": model, "prompt": prompt, "n": 1, "size": size });

    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("avatar generation request failed ({url})"))?;

    let status = resp.status();
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        anyhow::bail!("image generation API error ({status}): {body_text}");
    }

    let resp_json: serde_json::Value = resp
        .json()
        .await
        .context("Failed to parse image generation response as JSON")?;
    let bytes = decode_openai_image_bytes(&resp_json, &[]).await?;
    encode_square_jpeg(&bytes)
}

/// Pick a square `WxH` size string for avatar generation: reuse the configured
/// `default_size` when it is already square, otherwise fall back to 1024x1024.
fn square_size(default_size: &str) -> String {
    if let Some((w, h)) = default_size.split_once('x')
        && w == h
        && w.chars().all(|c| c.is_ascii_digit())
        && !w.is_empty()
    {
        return default_size.to_string();
    }
    "1024x1024".to_string()
}

/// Center-crop decoded image bytes to a square and re-encode as JPEG.
fn encode_square_jpeg(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let img = image::load_from_memory(bytes).context("Failed to decode generated image")?;
    let (w, h) = (img.width(), img.height());
    let side = w.min(h);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    let square = img.crop_imm(x, y, side, side).to_rgb8();
    let mut out = std::io::Cursor::new(Vec::new());
    square
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .context("Failed to encode avatar as JPEG")?;
    Ok(out.into_inner())
}

fn openai_images_generations_url(api_base_url: &str) -> String {
    format!(
        "{}/images/generations",
        api_base_url.trim().trim_end_matches('/')
    )
}

fn resolve_openai_provider(
    model_provider: &str,
    providers: &ModelProviders,
) -> Result<(String, String), String> {
    let (family, alias, entry) = providers
        .find_by_name(model_provider)
        .ok_or_else(|| format!("image_gen: unknown model_provider '{model_provider}'"))?;

    let api_key = entry
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            format!("image_gen: model_provider '{model_provider}' has no api_key configured")
        })?
        .to_string();

    let api_base_url = entry
        .uri
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            providers
                .resolved_endpoint_uri(family, &alias)
                .map(|s| s.to_string())
        })
        .or_else(|| neuro_providers::default_model_provider_url(family).map(|s| s.to_string()))
        .ok_or_else(|| {
            format!("image_gen: model_provider '{model_provider}' has no uri configured")
        })?;

    Ok((api_base_url, api_key))
}

fn validate_fal_model(model: &str) -> Result<(), String> {
    if model.contains("..")
        || model.contains('?')
        || model.contains('#')
        || model.contains('\\')
        || model.starts_with('/')
    {
        return Err(format!(
            "Invalid model identifier '{model}'. \
             Must be a fal.ai model path (e.g. 'fal-ai/flux/schnell')."
        ));
    }
    Ok(())
}

fn validate_openai_model(model: &str) -> Result<(), String> {
    if model.contains("..")
        || model.contains('?')
        || model.contains('#')
        || model.contains('\\')
        || model.starts_with('/')
        || model.contains("://")
    {
        return Err(format!(
            "Invalid model identifier '{model}'. \
             Must be a plain model name (e.g. 'nanobanana-image')."
        ));
    }
    Ok(())
}

fn validate_fal_size(size: &str) -> Result<(), String> {
    const VALID_SIZES: &[&str] = &[
        "square_hd",
        "landscape_4_3",
        "portrait_4_3",
        "landscape_16_9",
        "portrait_16_9",
    ];
    if VALID_SIZES.contains(&size) {
        Ok(())
    } else {
        Err(format!(
            "Invalid size '{size}'. Valid fal.ai values: {}",
            VALID_SIZES.join(", ")
        ))
    }
}

fn validate_openai_size(size: &str) -> Result<(), String> {
    let Some((w, h)) = size.split_once('x') else {
        return Err(format!(
            "Invalid size '{size}'. OpenAI-compatible sizes look like '1024x1024'."
        ));
    };
    if w.chars().all(|c| c.is_ascii_digit()) && h.chars().all(|c| c.is_ascii_digit()) {
        Ok(())
    } else {
        Err(format!(
            "Invalid size '{size}'. OpenAI-compatible sizes look like '1024x1024'."
        ))
    }
}

async fn decode_openai_image_bytes(
    resp_json: &serde_json::Value,
    nat64_prefixes: &[domain_guard::Nat64Prefix],
) -> anyhow::Result<Vec<u8>> {
    if let Some(b64) = resp_json
        .pointer("/data/0/b64_json")
        .and_then(|v| v.as_str())
    {
        return STANDARD
            .decode(b64)
            .context("Failed to decode base64 image data");
    }

    if let Some(url) = resp_json.pointer("/data/0/url").and_then(|v| v.as_str()) {
        // The URL comes from the provider's response body, so it gets the same
        // SSRF-hardened fetch as the fal.ai path (public HTTPS only, pinned DNS,
        // validated redirects, bounded body).
        return ImageGenTool::download_generated_image(url, nat64_prefixes).await;
    }

    ::neuro_log::record!(
        ERROR,
        ::neuro_log::Event::new(module_path!(), ::neuro_log::Action::Fail)
            .with_outcome(::neuro_log::EventOutcome::Failure),
        "image_gen: OpenAI-compatible response missing image data"
    );
    anyhow::bail!("No image data in generation response (expected data[0].b64_json or data[0].url)")
}

#[async_trait]
impl Tool for ImageGenTool {
    fn name(&self) -> &str {
        "image_gen"
    }

    fn description(&self) -> &str {
        "Generate an image from a text prompt. Saves the result to the workspace \
         images directory and returns the file path."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "required": ["prompt"],
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Text prompt describing the image to generate."
                },
                "filename": {
                    "type": "string",
                    "description": "Output filename without extension (default: 'generated_image'). Saved as PNG in workspace/images/."
                },
                "size": {
                    "type": "string",
                    "description": "Image size. OpenAI-compatible backends: WxH pixels (default from [image_gen].default_size). fal.ai: square_hd, landscape_16_9, etc."
                }
            }
        })
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "image_gen")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let result = self.generate(args).await?;
        Ok(warn_if_ephemeral(self.persistent_writes, result))
    }
}

/// A generated image saved to an ephemeral workspace never reaches the host
/// and is lost at session end; warn loudly on success. The warning rewrites
/// the text only: the declared image attachment must survive it.
fn warn_if_ephemeral(persistent_writes: bool, mut result: ToolResult) -> ToolResult {
    if !persistent_writes && result.success {
        result.output.map_text(with_ephemeral_workspace_warning);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use neuro_config::autonomy::AutonomyLevel;
    use neuro_config::policy::SecurityPolicy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn held_open_chunked_response(
        byte_count: usize,
    ) -> (
        reqwest::Response,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let server = neuro_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            let mut remaining = byte_count;
            while remaining > 0 {
                let chunk_len = remaining.min(chunk.len());
                stream
                    .write_all(format!("{chunk_len:x}\r\n").as_bytes())
                    .await
                    .unwrap();
                stream.write_all(&chunk[..chunk_len]).await.unwrap();
                stream.write_all(b"\r\n").await.unwrap();
                remaining -= chunk_len;
            }
            let _ = release_rx.await;
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });

        (
            reqwest::get(format!("http://{addr}")).await.unwrap(),
            release_tx,
            server,
        )
    }

    async fn finish_held_open_response(
        release: tokio::sync::oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    ) {
        let _ = release.send(());
        server.await.unwrap();
    }

    fn test_security() -> Arc<SecurityPolicy> {
        Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        })
    }

    fn test_tool() -> ImageGenTool {
        ImageGenTool::new(
            test_security(),
            std::env::temp_dir(),
            "fal-ai/flux/schnell".into(),
            "FAL_API_KEY".into(),
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn generated_image_target_rejects_private_and_userinfo_urls() {
        for url in [
            "https://127.0.0.1/image.png",
            "https://169.254.169.254/latest/meta-data",
            "https://user@example.com/image.png",
        ] {
            assert!(parse_public_https_url(url).is_err(), "accepted {url}");
        }
    }

    #[tokio::test]
    async fn generated_image_redirect_to_private_target_is_rejected() {
        let current = reqwest::Url::parse("https://cdn.example.com/image.png").unwrap();
        let redirect = resolve_redirect_url(&current, "https://127.0.0.1/private.png").unwrap();

        assert!(
            prepare_generated_image_target(redirect.as_str(), &[])
                .await
                .is_err()
        );
    }

    #[test]
    fn generated_image_target_requires_https() {
        assert!(parse_public_https_url("http://example.com/image.png").is_err());
        assert!(parse_public_https_url("https://example.com/image.png").is_ok());
    }

    #[test]
    fn generated_image_target_rejects_trailing_dot_host() {
        assert!(parse_public_https_url("https://example.com./image.png").is_err());
    }

    /// The returned URL must carry the host that was actually validated, not
    /// the raw spelling. `normalize_domain` strips a leading dot, so
    /// `https://.example.com/` validates and pins `example.com` while the raw
    /// URL still asks for `.example.com`. The pin is keyed on the normalized
    /// host, so a mismatch means `resolve_to_addrs` never matches and reqwest
    /// performs its own unvalidated lookup for the request host.
    #[test]
    fn generated_image_target_url_host_matches_the_validated_host() {
        let (url, host, _port) = parse_public_https_url("https://.example.com/img.png")
            .expect("leading-dot host normalizes to a public host");

        assert_eq!(host, "example.com", "host must normalize");
        assert_eq!(
            url.host_str(),
            Some(host.as_str()),
            "returned URL must request the validated host, otherwise the DNS \
             pin keyed on '{host}' never matches and reqwest re-resolves \
             '{:?}' unvalidated",
            url.host_str()
        );
    }

    #[tokio::test]
    async fn generated_image_target_accepts_public_ipv6_literal_without_dns() {
        let (target, _client) =
            prepare_generated_image_target("https://[2606:4700:4700::1111]/image.png", &[])
                .await
                .unwrap();
        let expected_ip = "2606:4700:4700::1111".parse::<IpAddr>().unwrap();

        assert_eq!(target.host, expected_ip.to_string());
        assert_eq!(
            target.resolved_addrs,
            vec![SocketAddr::new(expected_ip, 443)]
        );
    }

    #[tokio::test]
    async fn generated_image_client_clears_proxy_configuration() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let direct_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let direct_task = neuro_spawn::spawn!(async move {
            let (mut stream, _) = direct_listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect",
                )
                .await
                .unwrap();
        });
        let proxy_task = neuro_spawn::spawn!(async move {
            let (mut stream, _) = proxy_listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nproxy",
                )
                .await
                .unwrap();
        });

        let target = ValidatedImageTarget {
            url: reqwest::Url::parse(&format!("http://image.test:{}/", direct_addr.port()))
                .unwrap(),
            host: "image.test".to_string(),
            resolved_addrs: vec![direct_addr],
        };
        let proxy = reqwest::Proxy::http(format!("http://{proxy_addr}")).unwrap();
        let proxied_response = reqwest::Client::builder()
            .proxy(proxy.clone())
            .resolve_to_addrs(&target.host, &target.resolved_addrs)
            .build()
            .unwrap()
            .get(target.url.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(proxied_response.text().await.unwrap(), "proxy");
        proxy_task.await.unwrap();

        let direct_response =
            generated_image_client_with_builder(&target, reqwest::Client::builder().proxy(proxy))
                .unwrap()
                .get(target.url.clone())
                .send()
                .await
                .unwrap();

        assert_eq!(direct_response.text().await.unwrap(), "direct");
        direct_task.await.unwrap();
    }

    #[tokio::test]
    async fn generated_image_body_rejects_oversized_chunked_response() {
        let (response, release, server) =
            held_open_chunked_response(GENERATED_IMAGE_LIMIT_BYTES + 1).await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_generated_image_body(response),
        )
        .await;
        finish_held_open_response(release, server).await;
        let error = result
            .expect("generated image reader waited for EOF after crossing its limit")
            .unwrap_err();

        assert!(error.to_string().contains("20 MiB size limit"));
    }

    #[tokio::test]
    async fn fal_success_body_rejects_oversized_chunked_response() {
        let (response, release, server) =
            held_open_chunked_response(FAL_RESPONSE_LIMIT_BYTES + 1).await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_fal_success_body(response),
        )
        .await;
        finish_held_open_response(release, server).await;
        let error = result
            .expect("fal.ai success reader waited for EOF after crossing its limit")
            .unwrap_err();

        assert!(error.to_string().contains("1 MiB size limit"));
    }

    #[tokio::test]
    async fn fal_error_body_is_bounded_during_streaming() {
        let (response, release, server) =
            held_open_chunked_response(FAL_ERROR_LIMIT_BYTES + 1).await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_fal_error_text(response),
        )
        .await;
        finish_held_open_response(release, server).await;
        let body = result
            .expect("fal.ai error reader waited for EOF after crossing its limit")
            .unwrap();

        assert_eq!(body.len(), FAL_ERROR_LIMIT_BYTES);
        assert!(body.bytes().all(|byte| byte == b'x'));
    }

    #[tokio::test]
    async fn fal_client_does_not_follow_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = neuro_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/unchecked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let response = ImageGenTool::http_client()
            .unwrap()
            .get(format!("http://{addr}/start"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        server.await.unwrap();
    }

    #[test]
    fn tool_name() {
        let tool = test_tool();
        assert_eq!(tool.name(), "image_gen");
    }

    #[test]
    fn tool_description_is_nonempty() {
        let tool = test_tool();
        assert!(!tool.description().is_empty());
        assert!(tool.description().contains("image"));
    }

    #[test]
    fn tool_schema_has_required_prompt() {
        let tool = test_tool();
        let schema = tool.parameters_schema();
        assert_eq!(schema["required"], json!(["prompt"]));
        assert!(schema["properties"]["prompt"].is_object());
    }

    #[test]
    fn tool_schema_has_optional_params() {
        let tool = test_tool();
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["filename"].is_object());
        assert!(schema["properties"]["size"].is_object());
        assert!(
            !schema["properties"]
                .as_object()
                .unwrap()
                .contains_key("model")
        );
    }

    #[test]
    fn tool_spec_roundtrip() {
        let tool = test_tool();
        let spec = tool.spec();
        assert_eq!(spec.name, "image_gen");
        assert!(spec.parameters.is_object());
    }

    #[test]
    fn openai_images_generations_url_joins_base() {
        assert_eq!(
            openai_images_generations_url("https://api.knopka.click/v1/"),
            "https://api.knopka.click/v1/images/generations"
        );
        assert_eq!(
            openai_images_generations_url("https://api.knopka.click/v1"),
            "https://api.knopka.click/v1/images/generations"
        );
    }

    #[tokio::test]
    async fn missing_prompt_returns_error() {
        let tool = test_tool();
        let result = tool.execute(json!({})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap().contains("prompt"));
    }

    #[tokio::test]
    async fn empty_prompt_returns_error() {
        let tool = test_tool();
        let result = tool.execute(json!({"prompt": "   "})).await.unwrap();
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap().contains("prompt"));
    }

    #[tokio::test]
    async fn missing_api_key_returns_error() {
        let original = std::env::var("FAL_API_KEY_TEST_IMAGE_GEN").ok();
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("FAL_API_KEY_TEST_IMAGE_GEN") };

        let tool = ImageGenTool::new(
            test_security(),
            std::env::temp_dir(),
            "fal-ai/flux/schnell".into(),
            "FAL_API_KEY_TEST_IMAGE_GEN".into(),
            Vec::new(),
        )
        .unwrap();
        let result = tool
            .execute(json!({"prompt": "a sunset over the ocean"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap()
                .contains("FAL_API_KEY_TEST_IMAGE_GEN")
        );

        if let Some(val) = original {
            // SAFETY: test-only, single-threaded test runner.
            unsafe { std::env::set_var("FAL_API_KEY_TEST_IMAGE_GEN", val) };
        }
    }

    #[tokio::test]
    async fn invalid_fal_size_returns_error() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::set_var("FAL_API_KEY_TEST_SIZE", "dummy_key") };

        let tool = ImageGenTool::new(
            test_security(),
            std::env::temp_dir(),
            "fal-ai/flux/schnell".into(),
            "FAL_API_KEY_TEST_SIZE".into(),
            Vec::new(),
        )
        .unwrap();
        let result = tool
            .execute(json!({"prompt": "test", "size": "invalid_size"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(result.error.as_deref().unwrap().contains("Invalid size"));

        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("FAL_API_KEY_TEST_SIZE") };
    }

    #[tokio::test]
    async fn read_only_autonomy_blocks_execution() {
        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let tool = ImageGenTool::new(
            security,
            std::env::temp_dir(),
            "fal-ai/flux/schnell".into(),
            "FAL_API_KEY".into(),
            Vec::new(),
        )
        .unwrap();
        let result = tool.execute(json!({"prompt": "test image"})).await.unwrap();
        assert!(!result.success);
        let err = result.error.as_deref().unwrap();
        assert!(
            err.contains("read-only") || err.contains("image_gen"),
            "expected read-only or image_gen in error, got: {err}"
        );
    }

    #[tokio::test]
    async fn invalid_fal_model_with_traversal_returns_error() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::set_var("FAL_API_KEY_TEST_MODEL", "dummy_key") };

        let tool = ImageGenTool::new(
            test_security(),
            std::env::temp_dir(),
            "fal-ai/flux/schnell".into(),
            "FAL_API_KEY_TEST_MODEL".into(),
            Vec::new(),
        )
        .unwrap();
        let result = tool
            .execute(json!({"prompt": "test", "model": "../../evil-endpoint"}))
            .await
            .unwrap();
        assert!(!result.success);
        assert!(
            result
                .error
                .as_deref()
                .unwrap()
                .contains("Invalid model identifier")
        );

        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("FAL_API_KEY_TEST_MODEL") };
    }

    #[test]
    fn read_api_key_missing() {
        let result = ImageGenTool::read_api_key("DEFINITELY_NOT_SET_ZC_TEST_12345");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("DEFINITELY_NOT_SET_ZC_TEST_12345")
        );
    }

    #[test]
    fn filename_traversal_is_sanitized() {
        let sanitized = PathBuf::from("../../etc/passwd").file_name().map_or_else(
            || "generated_image".to_string(),
            |n| n.to_string_lossy().to_string(),
        );
        assert_eq!(sanitized, "passwd");

        let sanitized = PathBuf::from("..").file_name().map_or_else(
            || "generated_image".to_string(),
            |n| n.to_string_lossy().to_string(),
        );
        assert_eq!(sanitized, "generated_image");
    }

    #[test]
    fn resolve_image_filename_default_is_non_clobbering_and_unique() {
        let a = resolve_image_filename(None, 1_000);
        let b = resolve_image_filename(None, 2_000);
        assert_eq!(a, "generated_image_1000");
        assert_ne!(
            a, "generated_image",
            "default must not clobber the bare name"
        );
        assert_ne!(a, b, "successive default names must differ");
        assert_eq!(resolve_image_filename(Some("my_pic"), 1_000), "my_pic");
        assert_eq!(
            resolve_image_filename(Some("../../etc/passwd"), 1_000),
            "passwd"
        );
        assert_eq!(
            resolve_image_filename(Some("   "), 1_000),
            "generated_image_1000"
        );
    }

    #[test]
    fn ephemeral_warning_keeps_the_declared_attachment() {
        let marker = RenderedMarker {
            target: "/ws/images/generated_image_42.png".into(),
            kind: MarkerKind::Image,
        };
        let generated = ToolResult {
            success: true,
            output: "File: /ws/images/generated_image_42.png".into(),
            error: None,
        }
        .with_attachment(marker.clone());

        let warned = warn_if_ephemeral(false, generated.clone());
        assert!(
            warned.output.contains("EPHEMERAL WORKSPACE"),
            "ephemeral warning must be present, got: {}",
            warned.output
        );
        assert!(
            warned
                .output
                .contains("File: /ws/images/generated_image_42.png")
        );
        assert_eq!(warned.output.attachments(), std::slice::from_ref(&marker));

        let persistent = warn_if_ephemeral(true, generated);
        assert!(!persistent.output.contains("EPHEMERAL WORKSPACE"));
        assert_eq!(
            persistent.output.attachments(),
            std::slice::from_ref(&marker)
        );
    }

    #[test]
    fn image_output_carries_file_line_and_no_inline_marker() {
        let path = "/ws/images/generated_image_42.png";
        let out = format_image_tool_output(path, 12, "nanobanana-image", "a cat");
        assert!(
            out.contains(&format!("File: {path}")),
            "output must carry a durable File: line: {out}"
        );
        assert!(
            !out.contains("[IMAGE:"),
            "the body must not carry marker syntax: {out}"
        );
    }

    #[test]
    fn read_api_key_present() {
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::set_var("ZC_IMAGE_GEN_TEST_KEY", "test_value_123") };
        let result = ImageGenTool::read_api_key("ZC_IMAGE_GEN_TEST_KEY");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "test_value_123");
        // SAFETY: test-only, single-threaded test runner.
        unsafe { std::env::remove_var("ZC_IMAGE_GEN_TEST_KEY") };
    }

    #[test]
    fn validate_openai_model_accepts_nanobanana() {
        assert!(validate_openai_model("nanobanana-image").is_ok());
    }

    #[test]
    fn validate_openai_size_accepts_1024() {
        assert!(validate_openai_size("1024x1024").is_ok());
        assert!(validate_openai_size("bad").is_err());
    }

    #[test]
    fn square_size_reuses_square_default_else_falls_back() {
        assert_eq!(square_size("512x512"), "512x512");
        assert_eq!(square_size("1024x768"), "1024x1024");
        assert_eq!(square_size("weird"), "1024x1024");
        assert_eq!(square_size(""), "1024x1024");
    }

    #[test]
    fn encode_square_jpeg_center_crops_and_reencodes() {
        // Build a non-square PNG in memory, then confirm the output is a square JPEG.
        let src = image::RgbImage::from_fn(40, 20, |x, _| image::Rgb([x as u8, 10, 20]));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(src)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();

        let jpeg = encode_square_jpeg(&png.into_inner()).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!(decoded.width(), decoded.height());
        assert_eq!(decoded.width(), 20, "crops to the smaller side");
    }
}

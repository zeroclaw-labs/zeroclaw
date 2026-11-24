//! AIWorkers pairing for `neuro onboard`.
//!
//! The device-code flow, the `credentials.json` layout and the endpoints are
//! owned by `aiworkers-mcp`; this module speaks the same wire protocol so the
//! two stay interchangeable. `credentials.json` is the single store for the
//! parent `awp_` token and the `knopka_ai` LLM key — Neuro never copies the
//! parent token into its own config, only the LLM key lands in the provider
//! entry (which the builtin `aiworkers` MCP already resolves from).
//!
//! Secrets never leave this module in log or error text.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value};

const DEFAULT_API_BASE: &str = "https://ai.knopka.click";
const DEFAULT_LLM_BASE: &str = "https://api.knopka.click";
const DEFAULT_VERIFY_URL: &str = "https://t.me/aiworkersbot?start=mcplogin_{user_code}";

/// Models tried in order when picking the default for a fresh agent. The
/// first one the key is allowed to use wins; otherwise the key's first model.
const PREFERRED_MODELS: &[&str] = &["auto", "chat", "fast"];

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn api_base() -> String {
    std::env::var("AIWORKERS_API_BASE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .unwrap_or_else(|| env_or("SURVEY_API_BASE", DEFAULT_API_BASE))
}

fn llm_base() -> String {
    env_or("AIWORKERS_KNOPKA_AI_BASE", DEFAULT_LLM_BASE)
}

/// Same resolution order as `aiworkers-mcp`: `AIWORKERS_CREDENTIALS`, then
/// `~/.config/aiworkers/credentials.json`.
pub fn credentials_path() -> Result<PathBuf> {
    if let Ok(raw) = std::env::var("AIWORKERS_CREDENTIALS")
        && !raw.trim().is_empty()
    {
        return Ok(PathBuf::from(raw.trim()));
    }
    let home = directories::UserDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .ok_or_else(|| anyhow!("cannot resolve the home directory"))?;
    Ok(home
        .join(".config")
        .join("aiworkers")
        .join("credentials.json"))
}

/// Load `credentials.json`; a missing or unreadable file is an empty map.
pub fn load_credentials(path: &std::path::Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn save_credentials(path: &std::path::Path, creds: &Map<String, Value>) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("credentials path has no parent directory"))?;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).ok();
    }
    let body = serde_json::to_string_pretty(&Value::Object(creds.clone()))? + "\n";
    // Write-then-rename so a crash never leaves a truncated credentials file.
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = std::fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The parent `awp_` token, if paired.
pub fn parent_token(creds: &Map<String, Value>) -> Option<String> {
    creds
        .get("parent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The default LLM key (`knopka_ai.key`).
pub fn llm_key(creds: &Map<String, Value>) -> Option<String> {
    creds
        .get("knopka_ai")
        .and_then(|v| v.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The main (wallet root) LLM key (`knopka_ai_wallet.key`).
pub fn wallet_key(creds: &Map<String, Value>) -> Option<String> {
    creds
        .get("knopka_ai_wallet")
        .and_then(|v| v.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Persist the parent token, leaving every other credentials field intact.
pub fn store_parent_token(path: &std::path::Path, token: &str) -> Result<()> {
    let mut creds = load_credentials(path);
    creds.insert("parent".into(), Value::String(token.to_string()));
    save_credentials(path, &creds)
}

/// Persist an issued LLM key as `knopka_ai`, moving any previous one to
/// `knopka_ai_prev` (the same convention `aiworkers-mcp` uses).
pub fn store_llm_key(path: &std::path::Path, key: &str, alias: &str, prefix: &str) -> Result<()> {
    let mut creds = load_credentials(path);
    if let Some(prev) = creds.remove("knopka_ai") {
        creds.insert("knopka_ai_prev".into(), prev);
    }
    creds.insert(
        "knopka_ai".into(),
        serde_json::json!({ "key": key, "prefix": prefix, "key_alias": alias }),
    );
    save_credentials(path, &creds)
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build HTTP client")
}

/// A started device-code login.
#[derive(Debug, Clone)]
pub struct DeviceLogin {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: u64,
    /// Telegram link the human opens to confirm. Contains the short user code
    /// only — never a token.
    pub verify_url: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PairStatus {
    Pending,
    Confirmed { parent_token: String },
    Failed(String),
}

#[derive(Deserialize)]
struct DeviceStartBody {
    #[serde(default)]
    device_code: String,
    #[serde(default)]
    user_code: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

pub async fn device_start() -> Result<DeviceLogin> {
    let resp = client()?
        .post(format!("{}/api/mcp/identity/device/start", api_base()))
        .json(&serde_json::json!({}))
        .send()
        .await
        .context("pairing request failed")?;
    if !resp.status().is_success() {
        bail!("pairing is unavailable (HTTP {})", resp.status());
    }
    let body: DeviceStartBody = resp.json().await.context("unexpected pairing response")?;
    if body.device_code.is_empty() || body.user_code.is_empty() {
        bail!("pairing returned no codes");
    }
    let template = env_or("AIWORKERS_LOGIN_VERIFY_URL", DEFAULT_VERIFY_URL);
    Ok(DeviceLogin {
        verify_url: template.replace("{user_code}", &body.user_code),
        device_code: body.device_code,
        user_code: body.user_code,
        expires_in: body.expires_in.unwrap_or(600),
    })
}

pub async fn device_poll(device_code: &str) -> Result<PairStatus> {
    let resp = client()?
        .post(format!("{}/api/mcp/identity/device/poll", api_base()))
        .json(&serde_json::json!({ "device_code": device_code }))
        .send()
        .await
        .context("pairing poll failed")?;
    let data: Value = resp.json().await.context("unexpected poll response")?;
    Ok(parse_poll(&data))
}

fn parse_poll(data: &Value) -> PairStatus {
    match data.get("status").and_then(Value::as_str) {
        Some("pending") => PairStatus::Pending,
        Some("confirmed") => {
            let token = data
                .get("parent_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if token.is_empty() {
                PairStatus::Failed("confirmed but no token was returned".into())
            } else {
                PairStatus::Confirmed {
                    parent_token: token.to_string(),
                }
            }
        }
        Some(other) => PairStatus::Failed(other.to_string()),
        None => PairStatus::Failed("unexpected response".into()),
    }
}

/// Run pairing to completion: `on_start` shows the link and code, then this
/// polls until the human confirms or the code expires. The parent token is
/// written to `credentials.json` and never returned.
pub async fn pair(path: &std::path::Path, on_start: impl FnOnce(&DeviceLogin)) -> Result<()> {
    let login = device_start().await?;
    on_start(&login);
    let deadline = std::time::Instant::now() + Duration::from_secs(login.expires_in);
    let mut failures = 0u8;
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(3)).await;
        match device_poll(&login.device_code).await {
            Ok(PairStatus::Pending) => failures = 0,
            Ok(PairStatus::Confirmed { parent_token }) => {
                return store_parent_token(path, &parent_token);
            }
            Ok(PairStatus::Failed(why)) => bail!("pairing {why}"),
            Err(err) => {
                failures += 1;
                if failures >= 5 {
                    return Err(err.context("pairing poll failed repeatedly"));
                }
            }
        }
    }
    bail!("pairing code expired — run `neuro onboard` again")
}

/// Role price preview for the issue-confirmation prompt.
#[derive(Debug, Clone)]
pub struct RolePrice {
    pub role: String,
    pub title: String,
    pub usd: f64,
}

/// Fetch the public role catalog and return the price of `role`.
pub async fn role_price(role: &str) -> Result<RolePrice> {
    let data: Value = client()?
        .get(format!("{}/key/roles", llm_base()))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let entry = data
        .get("roles")
        .and_then(|r| r.get(role))
        .ok_or_else(|| anyhow!("role `{role}` is not offered"))?;
    Ok(RolePrice {
        role: role.to_string(),
        title: entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(role)
            .to_string(),
        usd: entry
            .get("default_salary_budget")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
    })
}

/// Result of retiring a parent token on the server.
#[derive(Debug, PartialEq, Eq)]
pub enum SelfRevoke {
    Revoked,
    /// The server no longer accepts the token (already revoked or expired).
    AlreadyInvalid,
}

/// Invalidate the parent `awp_` token `parent` on the server
/// (`POST /api/mcp/identity/self-revoke`, authorised by the token itself).
/// Child tokens, LLM keys and the wallet root key are not affected.
pub async fn self_revoke(parent: &str) -> Result<SelfRevoke> {
    let resp = client()?
        .post(format!("{}/api/mcp/identity/self-revoke", api_base()))
        .bearer_auth(parent)
        .json(&serde_json::json!({}))
        .send()
        .await
        .context("token revoke request failed")?;
    let status = resp.status();
    if status.is_success() {
        return Ok(SelfRevoke::Revoked);
    }
    match status.as_u16() {
        401 => Ok(SelfRevoke::AlreadyInvalid),
        404 | 405 => bail!(
            "the server has no token self-revoke endpoint yet (HTTP {status}); \
             revoke the token in the Mini App: {MINI_APP_URL}"
        ),
        _ => {
            let data: Value = resp.json().await.unwrap_or(Value::Null);
            let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
            bail!("token revoke refused (HTTP {status}) {msg}")
        }
    }
}

/// A freshly issued child key. `key` is shown by the gateway once.
#[derive(Debug, Clone)]
pub struct IssuedKey {
    pub key: String,
    pub prefix: String,
    pub alias: String,
}

/// Buy an LLM key **without** touching `credentials.json` (so it can be pinned
/// to one agent). **Charges the agent balance** — callers must have confirmed
/// with the human first. `plan` is required for subscription roles and empty
/// for plain ones.
pub async fn issue_key(parent: &str, role: &str, plan: &str, period: &str) -> Result<IssuedKey> {
    let mut body = serde_json::json!({ "role": role, "period": period });
    if !plan.is_empty() {
        body["plan"] = Value::String(plan.to_string());
    }
    let resp = client()?
        .post(format!("{}/api/mcp/ai-keys/issue", api_base()))
        .bearer_auth(parent)
        .json(&body)
        .send()
        .await
        .context("key issue request failed")?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let code = data.get("code").and_then(Value::as_str).unwrap_or("");
        let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
        bail!("key issue refused (HTTP {status}) {code} {msg}");
    }
    let text = |name: &str| data.get(name).and_then(Value::as_str).unwrap_or("");
    let key = text("key").trim();
    if key.is_empty() {
        bail!("key issue returned no key");
    }
    Ok(IssuedKey {
        key: key.to_string(),
        prefix: text("prefix").to_string(),
        alias: text("key_alias").to_string(),
    })
}

/// Buy and store an LLM key as the host's main key. **Charges the agent
/// balance** — callers must have confirmed with the human first. Returns
/// `(prefix, alias)`.
pub async fn issue_llm_key(
    path: &std::path::Path,
    parent: &str,
    role: &str,
    period: &str,
) -> Result<(String, String)> {
    let issued = issue_key(parent, role, "", period).await?;
    store_llm_key(path, &issued.key, &issued.alias, &issued.prefix)?;
    Ok((issued.prefix, issued.alias))
}

/// One purchasable subscription plan from the public catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanOffer {
    pub id: String,
    pub role: String,
    /// Plan name within the role (`Plus`, `Max 5x`).
    pub plan: String,
    pub label: String,
    pub week: Option<f64>,
    pub month: Option<f64>,
}

impl PlanOffer {
    /// Price for `period` (`week` | `month`), if the catalog has one.
    #[must_use]
    pub fn price(&self, period: &str) -> Option<f64> {
        match period {
            "week" => self.week,
            "month" => self.month,
            _ => None,
        }
    }
}

fn parse_plans(data: &Value) -> Vec<PlanOffer> {
    data.get("plans")
        .and_then(Value::as_array)
        .map(|plans| {
            plans
                .iter()
                .filter_map(|p| {
                    let text = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
                    let id = text("id");
                    let role = text("role");
                    if id.is_empty() || role.is_empty() {
                        return None;
                    }
                    let price = |k: &str| {
                        p.get("prices")
                            .and_then(|x| x.get(k))
                            .and_then(Value::as_f64)
                    };
                    Some(PlanOffer {
                        id: id.to_string(),
                        role: role.to_string(),
                        plan: text("plan").to_string(),
                        label: format!("{} {}", text("provider"), text("plan"))
                            .trim()
                            .to_string(),
                        week: price("week"),
                        month: price("month"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Fetch the public plan catalog (`GET /key/roles`).
pub async fn plan_catalog() -> Result<Vec<PlanOffer>> {
    let data: Value = client()?
        .get(format!("{}/key/roles", llm_base()))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(parse_plans(&data))
}

/// Fetch the wallet's main key (`POST /api/mcp/ai-keys/wallet/key`, parent
/// `awp_` only) and save it as `knopka_ai_wallet` — the same row
/// `aiworkers-mcp` writes. Free, but the human must have enabled it in the
/// Mini App (Ключи → Безопасность MCP). Does not touch `knopka_ai`.
pub async fn fetch_wallet_key(path: &std::path::Path, parent: &str) -> Result<()> {
    let resp = client()?
        .post(format!("{}/api/mcp/ai-keys/wallet/key", api_base()))
        .bearer_auth(parent)
        .json(&serde_json::json!({ "reason": "neuro onboard" }))
        .send()
        .await
        .context("wallet key request failed")?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let code = data.get("code").and_then(Value::as_str).unwrap_or("");
        let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
        let hint = match code {
            "wallet_reveal_disabled" => {
                " — enable it in the Mini App (Ключи → Безопасность MCP) and re-run `neuro onboard`"
            }
            "wallet_not_bound" => " — bind a wallet in the Mini App first",
            "wallet_key_not_provisioned" => " — open the Mini App → Ключ для ИИ",
            _ => "",
        };
        bail!("wallet key refused (HTTP {status}) {code} {msg}{hint}");
    }
    let key = data
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| anyhow!("wallet key response had no key"))?;
    let text = |name: &str| data.get(name).and_then(Value::as_str).unwrap_or("");
    let saved_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut creds = load_credentials(path);
    creds.insert(
        "knopka_ai_wallet".into(),
        serde_json::json!({
            "key": key,
            "prefix": text("prefix"),
            "key_alias": text("key_alias"),
            "eth_address": text("eth_address"),
            "saved_at": saved_at,
        }),
    );
    save_credentials(path, &creds)
}

/// Mini App entry point where the human enables models / manages the key.
pub const MINI_APP_URL: &str = "https://t.me/aiworkersbot";

/// Speech-to-text models served by the gateway (not listed in `/v1/models`).
pub const VOICE_MODELS: &[&str] = &["whisper-large-v3-turbo", "whisper-large-v3"];

/// Gateway Whisper-compatible transcription endpoint.
pub const TRANSCRIPTION_URL: &str = "https://api.knopka.click/v1/audio/transcriptions";

/// Image models are the ones whose id says so; the rest are chat models.
pub fn is_image_model(id: &str) -> bool {
    id.to_ascii_lowercase().contains("image")
}

pub fn chat_models(models: &[String]) -> Vec<String> {
    models
        .iter()
        .filter(|m| !is_image_model(m))
        .cloned()
        .collect()
}

pub fn image_models(models: &[String]) -> Vec<String> {
    models
        .iter()
        .filter(|m| is_image_model(m))
        .cloned()
        .collect()
}

/// Next entry after `current` (wrapping); the first one when `current` is
/// not in the list.
pub fn next_in_cycle(list: &[String], current: &str) -> Option<String> {
    let idx = list.iter().position(|m| m == current);
    list.get(idx.map_or(0, |i| (i + 1) % list.len())).cloned()
}

/// Point voice transcription and image generation at the gateway, using the
/// onboarded key. Only fills what is unset (or already points at the gateway),
/// so a user's own Groq / fal.ai setup is left alone.
pub fn apply_media_defaults(
    cfg: &mut neuro_config::schema::Config,
    provider_ref: &str,
    key: &str,
    models: &[String],
) -> Result<()> {
    if cfg.image_gen.model_provider.is_empty()
        && let Some(model) = image_models(models).into_iter().next()
    {
        cfg.set_prop_persistent("image_gen.enabled", "true")?;
        cfg.set_prop_persistent("image_gen.model_provider", provider_ref)?;
        cfg.set_prop_persistent("image_gen.default_model", &model)?;
    }
    let stt_unset = cfg
        .transcription
        .api_key
        .as_deref()
        .is_none_or(str::is_empty);
    let stt_on_gateway = cfg.transcription.api_url.contains("knopka.click");
    if stt_unset || stt_on_gateway {
        cfg.set_prop_persistent("transcription.enabled", "true")?;
        cfg.set_prop_persistent("transcription.api_url", TRANSCRIPTION_URL)?;
        cfg.set_prop_persistent("transcription.api_key", key)?;
        if stt_unset {
            cfg.set_prop_persistent("transcription.model", VOICE_MODELS[0])?;
        }
    }
    Ok(())
}

/// A bot made through the gateway's `/tg/bots/create`. The token is a secret:
/// callers store it in config and never print it.
#[derive(Clone, PartialEq, Eq)]
pub struct CreatedBot {
    pub token: String,
    pub username: String,
}

impl std::fmt::Debug for CreatedBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedBot")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// Telegram username for a fresh bot: `neuro_<agent>_<nonce>_bot`, latin
/// lowercase/digits/`_`, at most 32 chars, always ending in `bot`.
pub fn bot_username(agent: &str, nonce: &str) -> String {
    let slug: String = agent
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let slug = slug.trim_matches('_');
    let tail = format!("_{nonce}_bot");
    let head = "neuro_";
    let room = 32usize.saturating_sub(head.len() + tail.len());
    let slug: String = slug.chars().take(room).collect();
    format!("{head}{slug}{tail}")
}

fn parse_created_bot(data: &Value) -> Result<CreatedBot> {
    let text = |name: &str| {
        data.get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    };
    let token = text("token");
    if token.is_empty() || !token.contains(':') {
        bail!("bot creation returned no token");
    }
    let username = text("username").trim_start_matches('@');
    if username.is_empty() {
        bail!("bot creation returned no username");
    }
    Ok(CreatedBot {
        token: token.to_string(),
        username: username.to_string(),
    })
}

/// Create a bot through the gateway (`POST /tg/bots/create`, LLM key). The
/// server picks a userbot account and enforces 3 bots/day and 1/hour per key.
pub async fn create_bot(llm_key: &str, bot_name: &str, bot_username: &str) -> Result<CreatedBot> {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .context("failed to build HTTP client")?
        .post(format!("{}/tg/bots/create", llm_base()))
        .bearer_auth(llm_key)
        .json(&serde_json::json!({ "bot_name": bot_name, "bot_username": bot_username }))
        .send()
        .await
        .context("bot creation request failed")?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let why = ["error", "message", "detail"]
            .iter()
            .find_map(|k| data.get(*k).and_then(Value::as_str))
            .unwrap_or("");
        bail!("bot creation refused (HTTP {status}) {why}");
    }
    parse_created_bot(&data)
}

/// The human's own Telegram user id (`creator_id` from `whoami`), used to
/// authorize them on the new bot. `None` when the response has none.
pub async fn operator_telegram_id(parent: &str) -> Result<Option<String>> {
    let data: Value = client()?
        .get(format!("{}/api/mcp/whoami", api_base()))
        .bearer_auth(parent)
        .send()
        .await
        .context("whoami request failed")?
        .error_for_status()
        .context("whoami was refused")?
        .json()
        .await
        .context("unexpected whoami response")?;
    Ok(parse_creator_id(&data))
}

fn parse_creator_id(data: &Value) -> Option<String> {
    match data.get("creator_id")? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

/// What the gateway says about a key. Only non-secret fields.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeyProfile {
    pub models: Vec<String>,
    /// RFC 3339 expiry of the key; `None` means it does not expire.
    pub expires: Option<String>,
    pub max_budget: Option<f64>,
    pub spend: Option<f64>,
    pub rpm_limit: Option<u64>,
    pub tpm_limit: Option<u64>,
}

impl KeyProfile {
    /// Default model for a fresh agent.
    pub fn default_model(&self) -> Option<String> {
        PREFERRED_MODELS
            .iter()
            .find(|m| self.models.iter().any(|x| x == *m))
            .map(|m| (*m).to_string())
            .or_else(|| self.models.first().cloned())
    }
}

fn parse_key_info(data: &Value) -> KeyProfile {
    let info = data.get("info").unwrap_or(data);
    KeyProfile {
        models: info
            .get("models")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        expires: info
            .get("expires")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_string),
        max_budget: info.get("max_budget").and_then(Value::as_f64),
        spend: info.get("spend").and_then(Value::as_f64),
        rpm_limit: info.get("rpm_limit").and_then(Value::as_u64),
        tpm_limit: info.get("tpm_limit").and_then(Value::as_u64),
    }
}

/// `GET /key/info` for the given LLM key.
pub async fn key_profile(llm_key: &str) -> Result<KeyProfile> {
    let resp = client()?
        .get(format!("{}/key/info", llm_base()))
        .bearer_auth(llm_key)
        .send()
        .await
        .context("key info request failed")?;
    if !resp.status().is_success() {
        bail!(
            "the gateway rejected the key (HTTP {}); re-run `neuro onboard` after issuing a new one",
            resp.status()
        );
    }
    Ok(parse_key_info(&resp.json().await?))
}

/// `YYYY-MM-DD` part of an RFC 3339 timestamp, for display.
pub fn expiry_date(expires: &str) -> &str {
    expires.split(['T', ' ']).next().unwrap_or(expires)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_info_reads_expiry() {
        let p = parse_key_info(
            &serde_json::json!({"info": {"models": ["auto"], "expires": "2026-12-24T10:00:00+00:00"}}),
        );
        assert_eq!(p.expires.as_deref(), Some("2026-12-24T10:00:00+00:00"));
        assert_eq!(expiry_date(p.expires.as_deref().unwrap()), "2026-12-24");
        let p = parse_key_info(&serde_json::json!({"info": {"expires": null}}));
        assert_eq!(p.expires, None);
    }

    #[test]
    fn poll_parses_each_state() {
        assert_eq!(
            parse_poll(&serde_json::json!({"status": "pending"})),
            PairStatus::Pending
        );
        assert_eq!(
            parse_poll(&serde_json::json!({"status": "confirmed", "parent_token": " awp_x "})),
            PairStatus::Confirmed {
                parent_token: "awp_x".into()
            }
        );
        assert!(matches!(
            parse_poll(&serde_json::json!({"status": "confirmed"})),
            PairStatus::Failed(_)
        ));
        assert!(matches!(
            parse_poll(&serde_json::json!({"status": "expired"})),
            PairStatus::Failed(_)
        ));
        assert!(matches!(parse_poll(&Value::Null), PairStatus::Failed(_)));
    }

    #[test]
    fn store_parent_token_keeps_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(
            &path,
            r#"{"keys":{"surveys":{"token":"t"}},"knopka_ai":{"key":"k"}}"#,
        )
        .unwrap();
        store_parent_token(&path, "awp_new").unwrap();
        let creds = load_credentials(&path);
        assert_eq!(parent_token(&creds).as_deref(), Some("awp_new"));
        assert_eq!(llm_key(&creds).as_deref(), Some("k"));
        assert!(creds.get("keys").is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn wallet_key_reads_wallet_row_only() {
        let creds: Map<String, Value> = serde_json::from_str(
            r#"{"knopka_ai":{"key":"child"},"knopka_ai_wallet":{"key":" root "}}"#,
        )
        .unwrap();
        assert_eq!(wallet_key(&creds).as_deref(), Some("root"));
        assert_eq!(wallet_key(&Map::new()), None);
    }

    #[test]
    fn cycle_and_model_kinds() {
        let m: Vec<String> = ["auto", "chat", "nanobanana-image"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(chat_models(&m), vec!["auto", "chat"]);
        assert_eq!(image_models(&m), vec!["nanobanana-image"]);
        assert_eq!(
            next_in_cycle(&chat_models(&m), "auto").as_deref(),
            Some("chat")
        );
        assert_eq!(
            next_in_cycle(&chat_models(&m), "chat").as_deref(),
            Some("auto")
        );
        assert_eq!(
            next_in_cycle(&chat_models(&m), "zzz").as_deref(),
            Some("auto")
        );
        assert_eq!(next_in_cycle(&[], "x"), None);
    }

    #[test]
    fn media_defaults_fill_unset_and_keep_foreign_setup() {
        let models = vec!["auto".to_string(), "nanobanana-image".to_string()];
        let mut cfg = neuro_config::schema::Config::default();
        apply_media_defaults(&mut cfg, "aiworkers.default", "k", &models).unwrap();
        assert!(cfg.image_gen.enabled);
        assert_eq!(cfg.image_gen.default_model, "nanobanana-image");
        assert!(cfg.transcription.enabled);
        assert_eq!(cfg.transcription.api_url, TRANSCRIPTION_URL);
        assert_eq!(cfg.transcription.api_key.as_deref(), Some("k"));

        // Own Groq key stays untouched.
        let mut own = neuro_config::schema::Config::default();
        own.transcription.api_key = Some("groq-own".into());
        apply_media_defaults(&mut own, "aiworkers.default", "k", &models).unwrap();
        assert_eq!(own.transcription.api_key.as_deref(), Some("groq-own"));
    }

    #[test]
    fn bot_username_is_valid_and_bounded() {
        let u = bot_username("aiworkers", "a1b2");
        assert_eq!(u, "neuro_aiworkers_a1b2_bot");
        let long = bot_username("Very Long Agent Name With Spaces!!", "a1b2");
        assert!(long.len() <= 32, "{long}");
        assert!(long.ends_with("_a1b2_bot"));
        assert!(
            long.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );
    }

    #[test]
    fn created_bot_parsing() {
        let bot = parse_created_bot(&serde_json::json!({
            "status": "ok", "token": " 1:AA ", "username": "@x_bot", "account": "+1"
        }))
        .unwrap();
        assert_eq!(bot.token, "1:AA");
        assert_eq!(bot.username, "x_bot");
        assert!(!format!("{bot:?}").contains("AA"));
        assert!(parse_created_bot(&serde_json::json!({"username": "x_bot"})).is_err());
        assert!(parse_created_bot(&serde_json::json!({"token": "1:A"})).is_err());
    }

    #[test]
    fn creator_id_accepts_number_or_string() {
        assert_eq!(
            parse_creator_id(&serde_json::json!({"creator_id": 6397769150u64})).as_deref(),
            Some("6397769150")
        );
        assert_eq!(
            parse_creator_id(&serde_json::json!({"creator_id": " 42 "})).as_deref(),
            Some("42")
        );
        assert_eq!(parse_creator_id(&serde_json::json!({})), None);
    }

    #[test]
    fn store_llm_key_rotates_previous() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        store_llm_key(&path, "old", "a", "p").unwrap();
        store_llm_key(&path, "new", "b", "q").unwrap();
        let creds = load_credentials(&path);
        assert_eq!(llm_key(&creds).as_deref(), Some("new"));
        assert_eq!(creds["knopka_ai_prev"]["key"], "old");
    }

    #[test]
    fn key_info_picks_preferred_model() {
        let profile = parse_key_info(&serde_json::json!({
            "info": {
                "models": ["gpt-4o-mini", "chat", "auto"],
                "max_budget": 30.0,
                "spend": 1.5,
                "rpm_limit": null
            }
        }));
        assert_eq!(profile.default_model().as_deref(), Some("auto"));
        assert_eq!(profile.max_budget, Some(30.0));
        assert_eq!(profile.rpm_limit, None);
    }

    #[test]
    fn default_model_falls_back_to_first() {
        let profile = KeyProfile {
            models: vec!["deepseek-chat".into()],
            ..KeyProfile::default()
        };
        assert_eq!(profile.default_model().as_deref(), Some("deepseek-chat"));
        assert_eq!(KeyProfile::default().default_model(), None);
    }

    /// `neuro onboard` prints these through Fluent, which ignores fallbacks:
    /// a key missing from `cli.ftl` shows up as a raw `{key}` in the terminal.
    #[test]
    fn onboard_cli_strings_resolve() {
        let plain = [
            "cli-onboard-needs-tty",
            "cli-onboard-pairing",
            "cli-onboard-open-link",
            "cli-onboard-paired",
            "cli-onboard-no-key",
            "cli-onboard-choose-prompt",
            "cli-onboard-choose-wallet",
            "cli-onboard-choose-buy",
            "cli-onboard-bot-prompt",
            "cli-onboard-bot-no-operator",
            "cli-onboard-service-failed",
        ];
        for key in plain {
            assert!(crate::i18n::get_cli_string(key).is_some(), "missing {key}");
        }
        let with_args: [(&str, &[(&str, &str)]); 9] = [
            ("cli-onboard-bot-created", &[("username", "x_bot")]),
            (
                "cli-channels-telegram-link",
                &[("alias", "a"), ("username", "x_bot")],
            ),
            ("cli-onboard-bot-failed", &[("error", "boom")]),
            ("cli-onboard-service-ready", &[("action", "restarted")]),
            ("cli-onboard-code", &[("code", "ABCD"), ("secs", "600")]),
            ("cli-onboard-buy-key", &[("title", "T"), ("usd", "50.00")]),
            ("cli-onboard-key-issued", &[("prefix", "sk-ab")]),
            (
                "cli-onboard-profile",
                &[("model", "auto"), ("count", "4"), ("budget", "$30.00")],
            ),
            ("cli-onboard-complete", &[("alias", "aiworkers")]),
        ];
        for (key, args) in with_args {
            let out = crate::i18n::get_cli_string_with_args(key, args)
                .unwrap_or_else(|| panic!("missing {key}"));
            assert!(
                !out.contains("{$"),
                "{key} left a placeable unresolved: {out}"
            );
        }
    }

    #[test]
    fn plans_parse_from_catalog() {
        let plans = parse_plans(&serde_json::json!({"plans": [
            {"id": "chatgpt-go", "provider": "OpenAI", "role": "chatgpt", "plan": "Go",
             "prices": {"week": 2.33, "month": 8.0}},
            {"id": "", "role": "x"}
        ]}));
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].label, "OpenAI Go");
        assert_eq!(plans[0].price("month"), Some(8.0));
        assert_eq!(plans[0].price("year"), None);
    }
}
